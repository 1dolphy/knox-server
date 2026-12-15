package knox.ferric;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.NoSuchFileException;
import java.nio.file.Path;
import java.util.HexFormat;
import java.util.function.IntPredicate;
import zombie.core.raknet.UdpConnection;
import zombie.network.ConnectionManager;
import zombie.network.GameServer;
import zombie.network.IConnection;

/**
 * The front door names a player's slot (BORDER.md open 1; knox-frontdoor's ask,
 * {@code NOTE-frontdoor-ask-slot.md}; {@code KNOX_FERRIC_DOOR_SLOT=1} with
 * {@code KNOX_FERRIC_DOOR_SLOT_DIR}, set only by {@code layers.sh cross}).
 *
 * <p>42.22.2's {@code GameServer.receiveClientConnect(UdpConnection, LogonResult)} logs the
 * connection ({@code ConnectionManager.log}, offset 7), then takes {@code getFreeSlot()} (offset 10):
 * the lowest {@code i < udpEngine.getMaxConnections()} with {@code SlotToConnection[i] == null}, or
 * -1 (AccessDenied "ServerFull"). The player's online id is {@code slot * 4}. So two servers give a
 * player who crosses between them different ids unless the logins come in the same order.
 *
 * <p>Two redirects, both inside {@code receiveClientConnect} only: the {@code log} goes to
 * {@link #log}, which notes the connection for this thread and then logs as stock does; the
 * {@code getFreeSlot()} goes to {@link #freeSlot}, which gives the slot the door wrote for this
 * username when that slot is valid and free, and otherwise the stock lowest free slot.
 *
 * <p>The door's file: {@code <dir>/<lowercase hex of the UTF-8 username>}, holding the slot in
 * decimal (surrounding white space ignored), written before the door sends the Login. Hex, so no
 * username can name a path. Read once per login, on the thread that runs the login; nothing waits.
 */
public final class DoorSlot {
    /** {@link #stats} length. */
    public static final int OUT_LEN = 8;
    /** A slot file longer than this is not a slot. */
    static final long MAX_FILE_BYTES = 32;

    static volatile boolean on = "1".equals(System.getenv("KNOX_FERRIC_DOOR_SLOT"));
    static volatile Path dir = dirFromEnv();

    private static final ThreadLocal<IConnection> CURRENT = new ThreadLocal<>();
    private static final Object LOCK = new Object();
    static long asked, named, none, taken, bad, noConnection, stockCalls;

    private DoorSlot() {}

    private static Path dirFromEnv() {
        String d = System.getenv("KNOX_FERRIC_DOOR_SLOT_DIR");
        return d == null || d.isEmpty() ? null : Path.of(d);
    }

    /** Replaces {@code ConnectionManager.log(String, String, IConnection)} in {@code receiveClientConnect}. */
    public static void log(String a, String b, IConnection c) {
        CURRENT.set(c);
        ConnectionManager.log(a, b, c);
    }

    /** Replaces {@code GameServer.getFreeSlot()} in {@code receiveClientConnect}. */
    public static short freeSlot() {
        IConnection c = CURRENT.get();
        CURRENT.remove();
        UdpConnection[] slots = GameServer.SlotToConnection;
        int max = GameServer.udpEngine.getMaxConnections();
        String user = c instanceof UdpConnection u ? u.getUserName() : null;
        return (short) choose(user, c != null, max, slots.length, i -> slots[i] == null);
    }

    /** The stock rule: the lowest {@code i < max} with {@code free(i)}, else -1. */
    static int lowest(int max, IntPredicate free) {
        for (int i = 0; i < max; i++) {
            if (free.test(i)) {
                return i;
            }
        }
        return -1;
    }

    /** The file name the door writes for {@code user}. */
    public static String fileName(String user) {
        return HexFormat.of().formatHex(user.getBytes(StandardCharsets.UTF_8));
    }

    /**
     * The slot for a login: the door's, when it is valid ({@code 0 <= n < max}, {@code n < length})
     * and free; otherwise the stock lowest free slot. Off: always the stock slot.
     */
    static int choose(String user, boolean haveConnection, int max, int length, IntPredicate free) {
        String outcome;
        synchronized (LOCK) {
            if (!on) {
                stockCalls++;
                return lowest(max, free);
            }
            asked++;
        }
        Path d = dir;
        Integer wanted = null;
        if (!haveConnection || user == null || user.isEmpty() || d == null) {
            outcome = haveConnection ? "none" : "no-connection";
        } else {
            Path f = d.resolve(fileName(user));
            try {
                if (Files.size(f) > MAX_FILE_BYTES) {
                    outcome = "bad";
                } else {
                    String s = Files.readString(f, StandardCharsets.US_ASCII).strip();
                    int n = Integer.parseInt(s);
                    wanted = n;
                    if (n < 0 || n >= max || n >= length) {
                        outcome = "bad";
                    } else if (!free.test(n)) {
                        outcome = "taken";
                    } else {
                        outcome = "named";
                    }
                }
            } catch (NoSuchFileException e) {
                outcome = "none";
            } catch (IOException | NumberFormatException e) {
                outcome = "bad";
            }
        }
        int slot = outcome.equals("named") ? wanted : lowest(max, free);
        synchronized (LOCK) {
            switch (outcome) {
                case "named" -> named++;
                case "taken" -> taken++;
                case "bad" -> bad++;
                case "no-connection" -> noConnection++;
                default -> none++;
            }
        }
        System.out.println("knox-door-slot: user=" + user + " outcome=" + outcome
                + (wanted == null ? "" : " door=" + wanted) + " slot=" + slot);
        return slot;
    }

    /** on, asked, named, none, taken, bad, no connection, stock calls (switch off). */
    public static void stats(int[] out) {
        long[] v;
        synchronized (LOCK) {
            v = new long[] {on ? 1 : 0, asked, named, none, taken, bad, noConnection, stockCalls};
        }
        for (int i = 0; i < OUT_LEN && i < out.length; i++) {
            out[i] = (int) Math.min(Integer.MAX_VALUE, v[i]);
        }
    }

    /** For the check: switch, folder and counters, without the environment. */
    public static void testReset(boolean onValue, Path dirValue) {
        synchronized (LOCK) {
            on = onValue;
            dir = dirValue;
            asked = named = none = taken = bad = noConnection = stockCalls = 0;
        }
    }
}
