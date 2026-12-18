package knox.ferric;

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

import zombie.characters.Capability;
import zombie.core.logger.LoggerManager;
import zombie.core.raknet.UdpConnection;
import zombie.core.network.ByteBufferWriter;
import zombie.network.ConnectionManager;
import zombie.network.GameServer;
import zombie.network.LoginQueue;
import zombie.network.PacketTypes;
import zombie.network.ServerOptions;
import zombie.network.packets.INetworkPacket;
import zombie.network.packets.connection.QueuePacket;

/**
 * An admission queue for joins ({@code KNOX_FERRIC_ADMISSION=1}, {@code KNOX_FERRIC_ADMISSION_SLOTS=K}):
 * at most K connections load at once, the rest wait in line and are told their place.
 *
 * <p>Why: 1,000 load clients joining within about 150 s (rust-load-client, 2026-12-01) dropped
 * 615 of them on a 42.22.2 server with every Knox fix: 221 gave up after 120 s stuck loading, and
 * 394 were kicked by the game's own speed anti-cheat when the stalled main thread caught up on
 * their queued movement. A server meets that flood after every restart.
 *
 * <p>The stock server has one queue ({@code zombie.network.LoginQueue}, option
 * {@code LoginQueueEnabled}, off by default). Off, every join goes straight in: the flood. On, it
 * admits exactly one connection at a time ({@code currentLoginQueue}). This class keeps the stock
 * rules with K slots instead of one:
 * <ul>
 * <li>a request is admitted at once ({@code QueuePacket} ConnectionImmediate) if a slot is free,
 * no one is waiting ahead of it and, for a connection without {@code PriorityLogin}, the
 * players counted by {@link #getCountPlayers} are under MaxPlayers; a {@code PriorityLogin}
 * connection waits only behind other priority ones and ignores MaxPlayers, as in stock;</li>
 * <li>otherwise it waits in line (priority line first) and is sent its place (QueuePacket
 * PlaceInQueue) whenever the line moves (at most once a second) and every 20 s; the place is a
 * signed byte on the wire, so it is clamped to 127 (stock wraps past 127);</li>
 * <li>a slot is freed by the client's {@code LoginQueueDone} (the real client sends it when its
 * loading thread ends, after {@code IsoWorld.init}), by a disconnect, or after the stock
 * {@code LoginQueueConnectTimeout} seconds; a timed-out connection is not dropped, only its slot
 * is given to the next in line. Unlike stock, a slot is not freed when the server handles the
 * client's {@code PlayerConnect} ({@code isFullyConnected}): the slot covers the whole load.</li>
 * </ul>
 *
 * <p>ferric redirects the six calls the game makes into {@code LoginQueue}
 * ({@code QueuePacket.processServer}, {@code LoginQueueDonePacket.processServer},
 * {@code GameServer.main} twice, {@code GameServer$DelayedConnection.disconnect},
 * {@code QueuePacket.setInformationFields}) to the methods here with the same signatures. With
 * {@code KNOX_FERRIC_ADMISSION} not "1" each passes the call to {@code LoginQueue} unchanged (the
 * redirects' stock-path control). The queue logic itself is {@link Core}, with no game types, so
 * {@code java/check/AdmissionCheck.java} drives it offline.
 */
public final class Admission {
    /** {@link #stats} length. */
    public static final int OUT_LEN = 22;
    /** Places are re-sent to everyone waiting at least this often (stock: 20 s). */
    static final long PLACES_EVERY_MS = 20_000;
    /** A moved line is re-sent at most this often (1,000 waiting is 1,000 packets). */
    static final long PLACES_MOVED_MIN_MS = 1_000;

    static volatile boolean on = "1".equals(System.getenv("KNOX_FERRIC_ADMISSION"));

    public static void setEnabled(boolean enabled) {
        on = enabled;
    }
    static final int SLOTS = slotsFrom(System.getenv("KNOX_FERRIC_ADMISSION_SLOTS"));
    /** {@code KNOX_FERRIC_ADMISSION_MAX_SLOTS}: above SLOTS, the {@link Pacer} may raise the count up to it. */
    static final int MAX_SLOTS = Math.max(SLOTS, maxSlotsFrom(System.getenv("KNOX_FERRIC_ADMISSION_MAX_SLOTS")));
    /** {@code KNOX_FERRIC_ADMISSION_TARGET_MS}: the load time the pacer keeps joiners under (default 20 s). */
    static final long TARGET_MS = msFrom(System.getenv("KNOX_FERRIC_ADMISSION_TARGET_MS"), 20_000);
    static final long PACE_EVERY_MS = 2_000;
    /**
     * {@code KNOX_FERRIC_ADMISSION_STALL_MS} (default 3 s): a main-loop period this long counts against
     * the pace. 1 s held the pace down at 1,000 players (2026-12-01: 94 steps down, ending at 4 slots,
     * waits longer than a fixed 16), where periods near 1 s come with the load itself.
     */
    static final long STALL_MS = msFrom(System.getenv("KNOX_FERRIC_ADMISSION_STALL_MS"), 3_000);
    /** The pacer never goes under this many (or SLOTS, if fewer). */
    static final int FLOOR = 4;

    /** 0 (no pacing) for anything not a whole number above 0. */
    public static int maxSlotsFrom(String v) {
        try {
            int k = Integer.parseInt(v == null ? "" : v.trim());
            return k >= 1 ? Math.min(k, 1024) : 0;
        } catch (NumberFormatException e) {
            return 0;
        }
    }

    public static long msFrom(String v, long dflt) {
        try {
            long ms = Long.parseLong(v == null ? "" : v.trim());
            return ms >= 1_000 && ms <= 600_000 ? ms : dflt;
        } catch (NumberFormatException e) {
            return dflt;
        }
    }

    public static int slotsFrom(String v) {
        try {
            int k = Integer.parseInt(v == null ? "" : v.trim());
            return k >= 1 ? Math.min(k, 1024) : 8;
        } catch (NumberFormatException e) {
            return 8;
        }
    }

    /**
     * The line and the slots, for any connection type. Every method is synchronized: requests and
     * the done packet arrive on packet-handling paths, and the disconnect may come from another
     * thread than the main loop's {@code update}.
     */
    public static final class Core<C> {
        private int slots;
        private final ArrayDeque<C> priority = new ArrayDeque<>();
        private final ArrayDeque<C> line = new ArrayDeque<>();
        /** Admitted and loading: the time its slot runs out. */
        private final LinkedHashMap<C, Long> loading = new LinkedHashMap<>();
        /** Admitted and loading: when it was admitted (its load time is measured from here). */
        private final java.util.HashMap<C, Long> admittedAt = new java.util.HashMap<>();
        public long admitted, admittedAtOnce, waited, done, timedOut, left, mostWaiting, mostLoading;
        /** The line changed since places were last sent. */
        boolean moved;

        public Core(int slots) {
            this.slots = Math.max(1, slots);
        }

        /** The slot count from now on ({@link Pacer}); connections already loading keep their slots. */
        public synchronized void setSlots(int k) {
            slots = Math.max(1, k);
        }

        public synchronized int slots() {
            return slots;
        }

        /** Every slot taken and someone waiting: the queue, not the joins, is the limit. */
        public synchronized boolean saturated() {
            return loading.size() >= slots && !(priority.isEmpty() && line.isEmpty());
        }

        /** A join. Returns true if it is admitted now (the caller sends ConnectionImmediate). */
        public synchronized boolean request(C c, boolean isPriority, boolean underMaxPlayers, long now, long timeoutMs) {
            if (loading.containsKey(c) || priority.contains(c) || line.contains(c)) {
                return false; // asked twice: keep its place
            }
            boolean free = loading.size() < slots;
            boolean atOnce = isPriority
                    ? free && priority.isEmpty()
                    : free && priority.isEmpty() && line.isEmpty() && underMaxPlayers;
            if (atOnce) {
                admit(c, now, timeoutMs);
                admittedAtOnce++;
                return true;
            }
            (isPriority ? priority : line).addLast(c);
            waited++;
            moved = true;
            mostWaiting = Math.max(mostWaiting, priority.size() + line.size());
            return false;
        }

        private void admit(C c, long now, long timeoutMs) {
            loading.put(c, now + timeoutMs);
            admittedAt.put(c, now);
            admitted++;
            mostLoading = Math.max(mostLoading, loading.size());
        }

        /** The client says it has loaded: its slot is free. Returns its load time (ms), or -1 if it was not loading. */
        public synchronized long done(C c, long now) {
            Long at = admittedAt.remove(c);
            if (loading.remove(c) != null) {
                done++;
                return at == null ? -1 : now - at;
            }
            return -1;
        }

        /** A connection went away: out of the line or its slot. */
        public synchronized void leave(C c) {
            admittedAt.remove(c);
            boolean was = loading.remove(c) != null;
            was |= priority.remove(c);
            was |= line.remove(c);
            if (was) {
                left++;
                moved = true;
            }
        }

        /** Slots whose time ran out, freed (the connections are not dropped). */
        public synchronized List<C> expire(long now) {
            List<C> out = new ArrayList<>();
            for (Iterator<Map.Entry<C, Long>> it = loading.entrySet().iterator(); it.hasNext(); ) {
                Map.Entry<C, Long> e = it.next();
                if (e.getValue() <= now) {
                    out.add(e.getKey());
                    admittedAt.remove(e.getKey());
                    it.remove();
                    timedOut++;
                }
            }
            return out;
        }

        /**
         * Admits from the line into free slots: the priority line first, then the line while
         * {@code roomUnderMax} (players that may still join before MaxPlayers) lasts.
         */
        public synchronized List<C> fill(long now, long timeoutMs, int roomUnderMax) {
            List<C> out = new ArrayList<>();
            while (loading.size() < slots && !priority.isEmpty()) {
                C c = priority.pollFirst();
                admit(c, now, timeoutMs);
                out.add(c);
            }
            int room = roomUnderMax;
            while (loading.size() < slots && !line.isEmpty() && room > 0) {
                C c = line.pollFirst();
                admit(c, now, timeoutMs);
                out.add(c);
                room--;
            }
            if (!out.isEmpty()) {
                moved = true;
            }
            return out;
        }

        /** Waiting (in either line) or loading. */
        public synchronized boolean contains(C c) {
            return loading.containsKey(c) || priority.contains(c) || line.contains(c);
        }

        /** Waiting in either line (not yet admitted). */
        public synchronized boolean isWaiting(C c) {
            return priority.contains(c) || line.contains(c);
        }

        /** Everyone waiting, in order, with its place (1-based, the priority line first). */
        public synchronized List<Map.Entry<C, Integer>> places() {
            List<Map.Entry<C, Integer>> out = new ArrayList<>(priority.size() + line.size());
            int i = 1;
            for (C c : priority) {
                out.add(Map.entry(c, i++));
            }
            for (C c : line) {
                out.add(Map.entry(c, i++));
            }
            moved = false;
            return out;
        }

        public synchronized int loadingCount() {
            return loading.size();
        }

        public synchronized int waitingCount() {
            return priority.size() + line.size();
        }
    }

    /**
     * How many may load at once, adjusted while the server runs ({@code KNOX_FERRIC_ADMISSION_MAX_SLOTS=M}
     * above the starting K; without it the count stays K). The stock failure in a join flood is loads
     * that never finish: 453 of 1,000 timed out at the client's 120 s (stock join path, 2026-12-01),
     * while 16 at a time loaded in 9 s (p50) and dropped none but made the last joiner wait 694 s. So
     * the signal is the joiners' own load time, as TCP paces on its round trips: every
     * {@code everyMs}, if the slots are all taken with people waiting and the recent load time
     * (moving average of finished loads) is under {@code targetMs}, one more eighth (at least one)
     * up to M; if a load ran past 1.5 x target, a slot timed out, or the main loop stalled longer
     * than {@code stallMs} since the last step, a quarter fewer, down to the floor. The tick period
     * itself is not the signal: at 1,000 players the loop is over budget whatever the queue does.
     */
    public static final class Pacer {
        final int floor, ceiling;
        final long targetMs, everyMs, stallMs;
        private int slots;
        private double loadAvgMs = -1;
        private long lastStep = Long.MIN_VALUE, worstLoadMs, worstPeriodMs;
        private int timeouts;
        public long ups, downs, loads, downsLoad, downsTimeout, downsStall, worstPeriodSeenMs;
        public int most, least;

        public Pacer(int start, int floor, int ceiling, long targetMs, long everyMs, long stallMs) {
            this.ceiling = Math.max(1, ceiling);
            this.floor = Math.max(1, Math.min(floor, this.ceiling));
            this.slots = Math.max(this.floor, Math.min(start, this.ceiling));
            this.targetMs = targetMs;
            this.everyMs = everyMs;
            this.stallMs = stallMs;
            most = least = slots;
        }

        public synchronized void loaded(long ms) {
            if (ms < 0) {
                return;
            }
            loads++;
            loadAvgMs = loadAvgMs < 0 ? ms : 0.8 * loadAvgMs + 0.2 * ms;
            worstLoadMs = Math.max(worstLoadMs, ms);
        }

        public synchronized void timedOut() {
            timeouts++;
        }

        /** One main-loop period (ms since the previous {@code update}). */
        public synchronized void period(long ms) {
            worstPeriodMs = Math.max(worstPeriodMs, ms);
            worstPeriodSeenMs = Math.max(worstPeriodSeenMs, ms);
        }

        /** The slot count for now; changes it at most once per {@code everyMs}. */
        public synchronized int step(long now, boolean saturated) {
            if (lastStep != Long.MIN_VALUE && now - lastStep < everyMs) {
                return slots;
            }
            lastStep = now;
            boolean slowLoad = worstLoadMs > targetMs * 3 / 2, stalled = worstPeriodMs > stallMs;
            boolean over = timeouts > 0 || slowLoad || stalled;
            if (over && slots > floor) {
                slots = Math.max(floor, slots * 3 / 4);
                downs++;
                // Each cause counted (one step may have several).
                downsTimeout += timeouts > 0 ? 1 : 0;
                downsLoad += slowLoad ? 1 : 0;
                downsStall += stalled ? 1 : 0;
            } else if (!over && saturated && slots < ceiling && (loadAvgMs < 0 || loadAvgMs < targetMs)) {
                slots = Math.min(ceiling, slots + Math.max(1, slots / 8));
                ups++;
            }
            timeouts = 0;
            worstLoadMs = 0;
            worstPeriodMs = 0;
            most = Math.max(most, slots);
            least = Math.min(least, slots);
            return slots;
        }

        public synchronized int slots() {
            return slots;
        }

        public synchronized long loadAvgMs() {
            return Math.round(Math.max(0, loadAvgMs));
        }
    }

    static final Core<UdpConnection> CORE = new Core<>(SLOTS);
    static final Pacer PACER = new Pacer(SLOTS, Math.min(FLOOR, SLOTS), MAX_SLOTS, TARGET_MS, PACE_EVERY_MS, STALL_MS);
    private static long placesSentAt;
    private static long lastUpdateAt;
    private static long placePackets;

    private static long timeoutMs() {
        return ServerOptions.getInstance().loginQueueConnectTimeout.getValue() * 1000L;
    }

    private static boolean isPriority(UdpConnection c) {
        return c.getRole() != null && c.getRole().hasCapability(Capability.PriorityLogin);
    }

    private static void sendImmediate(UdpConnection c) {
        c.setWasInLoadingQueue(true);
        QueuePacket p = new QueuePacket();
        p.setConnectionImmediate();
        p.setInformationFields();
        ByteBufferWriter b = c.startPacket();
        PacketTypes.PacketType.LoginQueueRequest.doPacket(b);
        p.write(b);
        PacketTypes.PacketType.LoginQueueRequest.send(c);
        ConnectionManager.log("send-packet", "login-queue-request", c);
    }

    private static void sendPlaces(long now) {
        placesSentAt = now;
        List<Map.Entry<UdpConnection, Integer>> all = CORE.places();
        if (all.isEmpty()) {
            return;
        }
        QueuePacket p = new QueuePacket();
        p.setInformationFields();
        for (Map.Entry<UdpConnection, Integer> e : all) {
            p.setPlaceInQueue((byte) Math.min(127, e.getValue()));
            ByteBufferWriter b = e.getKey().startPacket();
            PacketTypes.PacketType.LoginQueueRequest.doPacket(b);
            p.write(b);
            PacketTypes.PacketType.LoginQueueRequest.send(e.getKey());
            placePackets++;
        }
    }

    private static void fill(long now) {
        int room = ServerOptions.getInstance().getMaxPlayers() - getCountPlayers();
        for (UdpConnection c : CORE.fill(now, timeoutMs(), room)) {
            sendImmediate(c);
        }
    }

    /** Redirect of {@code LoginQueue.receiveServerLoginQueueRequest} (in {@code QueuePacket.processServer}). */
    public static void receiveServerLoginQueueRequest(UdpConnection c) {
        if (!on) {
            LoginQueue.receiveServerLoginQueueRequest(c);
            return;
        }
        boolean prio = isPriority(c);
        LoggerManager.getLogger("user").write("login queue request " + c.getIDStr() + " \"" + c.getUserName() + "\"" + (prio ? " preferred" : "") + " (knox admission, " + CORE.slots() + " slots)");
        long now = System.currentTimeMillis();
        if (CORE.request(c, prio, getCountPlayers() < ServerOptions.getInstance().getMaxPlayers(), now, timeoutMs())) {
            sendImmediate(c);
        } else if (now - placesSentAt >= PLACES_MOVED_MIN_MS) {
            sendPlaces(now);
        }
    }

    /** Redirect of {@code LoginQueue.receiveLoginQueueDone} (in {@code LoginQueueDonePacket.processServer}). */
    public static void receiveLoginQueueDone(long loadMs, UdpConnection c) {
        if (!on) {
            LoginQueue.receiveLoginQueueDone(loadMs, c);
            return;
        }
        LoggerManager.getLogger("user").write("player " + c.getUserName() + " loaded in " + loadMs + " ms (knox admission)");
        long now = System.currentTimeMillis();
        PACER.loaded(CORE.done(c, now));
        fill(now);
        ConnectionManager.log("receive-packet", "login-queue-done", c);
        INetworkPacket.send(c, PacketTypes.PacketType.LoginQueueDone, 0L);
    }

    /** Redirect of {@code LoginQueue.update} (in {@code GameServer.main}). */
    public static void update() {
        if (!on) {
            LoginQueue.update();
            return;
        }
        long now = System.currentTimeMillis();
        if (lastUpdateAt != 0) {
            PACER.period(now - lastUpdateAt);
        }
        lastUpdateAt = now;
        for (UdpConnection c : CORE.expire(now)) {
            PACER.timedOut();
            LoggerManager.getLogger("user").write("login queue: " + c.getUserName() + " did not finish loading in " + timeoutMs() / 1000 + " s; its slot goes to the next in line (knox admission)");
        }
        if (MAX_SLOTS > SLOTS) {
            int k = PACER.step(now, CORE.saturated());
            if (k != CORE.slots()) {
                LoggerManager.getLogger("user").write("login queue: " + k + " may load at once (was " + CORE.slots() + "; recent load " + PACER.loadAvgMs() + " ms, knox admission)");
                CORE.setSlots(k);
            }
        }
        fill(now);
        long since = now - placesSentAt;
        if ((CORE.moved && since >= PLACES_MOVED_MIN_MS) || since >= PLACES_EVERY_MS) {
            sendPlaces(now);
        }
    }

    /** Redirect of {@code LoginQueue.disconnect} (in {@code GameServer$DelayedConnection.disconnect}). */
    public static void disconnect(UdpConnection c) {
        if (!on) {
            LoginQueue.disconnect(c);
            return;
        }
        CORE.leave(c);
    }

    /** Redirect of {@code LoginQueue.isInTheQueue} (in {@code GameServer.main}). */
    public static boolean isInTheQueue(UdpConnection c) {
        if (!on) {
            return LoginQueue.isInTheQueue(c);
        }
        return CORE.contains(c);
    }

    /**
     * Redirect of {@code LoginQueue.getCountPlayers} (in {@code QueuePacket.setInformationFields}):
     * as stock, the connections that came through the queue and are no longer waiting in it,
     * leaving out those hidden from the user list.
     */
    public static int getCountPlayers() {
        if (!on) {
            return LoginQueue.getCountPlayers();
        }
        int n = 0;
        List<UdpConnection> all = GameServer.udpEngine.connections;
        for (int i = 0; i < all.size(); i++) {
            UdpConnection c = all.get(i);
            if (c.getRole() == null || c.getRole().hasCapability(Capability.HideFromSteamUserList)) {
                continue;
            }
            if (c.wasInLoadingQueue() && !CORE.isWaiting(c)) {
                n++;
            }
        }
        return n;
    }

    /**
     * Counters for knox-ferric's results, in this order: on, slots, admitted, admitted at once,
     * waited, done, timed out, left, most waiting, most loading, place packets, waiting now, max
     * slots, slots now, most slots, pacer steps up, pacer steps down, recent load ms, steps down for
     * a slow load, for a timeout, for a stall, the longest main-loop period seen (ms).
     */
    public static void stats(int[] out) {
        long[] v = {on ? 1 : 0, SLOTS, CORE.admitted, CORE.admittedAtOnce, CORE.waited, CORE.done, CORE.timedOut,
            CORE.left, CORE.mostWaiting, CORE.mostLoading, placePackets, CORE.waitingCount(),
            MAX_SLOTS, CORE.slots(), PACER.most, PACER.ups, PACER.downs, PACER.loadAvgMs(),
            PACER.downsLoad, PACER.downsTimeout, PACER.downsStall, PACER.worstPeriodSeenMs};
        for (int i = 0; i < Math.min(out.length, v.length); i++) {
            out[i] = (int) Math.min(Integer.MAX_VALUE, v[i]);
        }
    }

    private Admission() {
    }
}
