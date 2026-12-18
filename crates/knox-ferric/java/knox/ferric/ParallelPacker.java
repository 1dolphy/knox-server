package knox.ferric;

import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashSet;
import java.util.LinkedList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import zombie.characters.IsoZombie;
import zombie.core.network.ByteBufferWriter;
import zombie.core.raknet.UdpConnection;
import zombie.core.utils.UpdateLimit;
import zombie.debug.DebugType;
import zombie.debug.LogSeverity;
import zombie.iso.Vector3;
import zombie.network.GameServer;
import zombie.network.IConnection;
import zombie.network.PacketTypes;
import zombie.network.ServerMap;
import zombie.network.packets.character.ZombieListPacket;
import zombie.network.packets.character.ZombiePacket;
import zombie.popman.NetworkZombieList;
import zombie.popman.NetworkZombieManager;
import zombie.popman.NetworkZombiePacker;

/**
 * Multi-core work-stealing {@code NetworkZombiePacker.postupdate} with a zero-allocation
 * same-tick {@code ZombiePacket} Wire Arena and pure-Java bitset spatial grid (wall 0p,
 * {@code KNOX_FERRIC_PARALLEL_PACKER=1}).
 *
 * <p>In stock 42.22.2, {@code ServerMap.postupdate()} calls {@code NetworkZombiePacker.postupdate()}
 * on the single main thread (10.5% of the entire main thread at 500 players in town, JFR series 11).
 * Stock walks every connection sequentially, re-serializes the exact same {@code ZombiePacket} up
 * to 500 times per tick (up to 150,000+ {@code ZombiePacket.write()} calls/tick), runs an O(N^2)
 * {@code LinkedList.contains} loop when zombie ownership changes, and boxes {@code Short} /
 * {@code Object[2]} on every deleted-zombie notification.
 *
 * <p>Wall 0p redirects {@code NetworkZombiePacker.postupdate()V} inside {@code ServerMap.postupdate}:
 * <ol>
 *   <li><b>Coordinator (main thread, zero alloc):</b> runs stock {@code updateAuth()}, snapshots
 *       {@code zombiesReceived -> zombiesProcessing} and {@code zombiesDeleted -> zombiesDeletedForSending}
 *       under stock monitors, runs {@code getZombieAuth} + {@code ZombieList} sends + O(1)
 *       generation-stamped {@code zombiesRequest} dedup, drains per-connection requested zombies
 *       (calling {@code z.zombiePacket.set(z)} in stock order), and builds a flat primitive 2D
 *       spatial grid over {@code zombiesProcessing} (zero JNI round-trips).</li>
 *   <li><b>Same-Tick Wire Arena:</b> encodes each unique {@code IsoZombie.zombiePacket} <b>once</b>
 *       via stock {@code ZombiePacket.write(ByteBufferWriter)} into a reusable {@code byte[]} arena
 *       indexed by {@code onlineId & 0xFFFF} (with generation stamp). Every observing connection
 *       emits the zombie with a single bulk {@code ByteBuffer.put(arena, off, len)} memcpy.</li>
 *   <li><b>Multi-Core Fan-Out:</b> a persistent warm work-stealing pool ({@code 4..12} daemon
 *       threads) processes all connections in parallel: queries the read-only spatial grid into a
 *       thread-local {@code long[]} bitset (ascending {@code Long.numberOfTrailingZeros} scan,
 *       exact stock {@code zombiesProcessing} order, zero sorting), emits {@code ZombieDeleteOnClient}
 *       directly without boxing, assembles {@code ZombieSynchronizationPacket} from the Wire Arena,
 *       and sends through {@code UdpConnection.startPacket()} / {@code PacketType.send()} (which
 *       are synchronized per connection via {@code bufferLock} and natively via
 *       {@code RakNetPeerInterface.sendLock}).</li>
 * </ol>
 */
public final class ParallelPacker {
    /** {@link #stats} length. */
    public static final int OUT_LEN = 12;

    static final int CELL_SHIFT = 4; // 16-tile spatial grid cells
    static final int GRID_BUCKETS = 4096;
    static final int GRID_MASK = GRID_BUCKETS - 1;
    static final int MAX_CELLS_PER_CONN = 512;
    static final float POS_SLACK = 2.0f;
    static final int MAX_REQUEST_PER_CONN = 300;
    static final int MAX_ZOMBIE_PACKET_BYTES = 256;

    static volatile boolean on = "1".equals(System.getenv("KNOX_FERRIC_PARALLEL_PACKER"));

    public static void setEnabled(boolean enabled) {
        on = enabled;
    }
    static volatile boolean verify = "1".equals(System.getenv("KNOX_FERRIC_PARALLEL_PACKER_VERIFY"));
    static volatile int configuredThreads = parseThreads(System.getenv("KNOX_FERRIC_PARALLEL_PACKER_THREADS"));
    static volatile int parallelMinConns = parseMinConns(System.getenv("KNOX_FERRIC_PARALLEL_PACKER_MIN"));

    /** Negative control for {@code ParallelPackerCheck}: flip 1 byte on Wire Arena lookup. */
    public static volatile boolean corruptArenaByte = false;

    private static final MethodHandle MH_UPDATE_AUTH;
    private static final MethodHandle MH_Z_DELETED;
    private static final MethodHandle MH_Z_DELETED_SEND;
    private static final MethodHandle MH_Z_RECEIVED;
    private static final MethodHandle MH_Z_PROCESSING;
    private static final MethodHandle MH_EXTRA_UPDATE;
    private static final MethodHandle MH_RELIABLE_LIMIT;
    private static final Throwable LOOKUP_FAILED;

    static {
        MethodHandle mhAuth = null, mhDel = null, mhDelSend = null, mhRecv = null;
        MethodHandle mhProc = null, mhExtra = null, mhRel = null;
        Throwable fail = null;
        try {
            MethodHandles.Lookup lk = MethodHandles.privateLookupIn(NetworkZombiePacker.class, MethodHandles.lookup());
            mhAuth = lk.findVirtual(NetworkZombiePacker.class, "updateAuth", MethodType.methodType(void.class));
            mhDel = lk.findGetter(NetworkZombiePacker.class, "zombiesDeleted", ArrayList.class);
            mhDelSend = lk.findGetter(NetworkZombiePacker.class, "zombiesDeletedForSending", ArrayList.class);
            mhRecv = lk.findGetter(NetworkZombiePacker.class, "zombiesReceived", HashSet.class);
            mhProc = lk.findGetter(NetworkZombiePacker.class, "zombiesProcessing", ArrayList.class);
            mhExtra = lk.findGetter(NetworkZombiePacker.class, "extraUpdate", HashSet.class);
            mhRel = lk.findGetter(NetworkZombiePacker.class, "zombieSynchronizationReliableLimit", UpdateLimit.class);
        } catch (Throwable t) {
            fail = t;
        }
        MH_UPDATE_AUTH = mhAuth;
        MH_Z_DELETED = mhDel;
        MH_Z_DELETED_SEND = mhDelSend;
        MH_Z_RECEIVED = mhRecv;
        MH_Z_PROCESSING = mhProc;
        MH_EXTRA_UPDATE = mhExtra;
        MH_RELIABLE_LIMIT = mhRel;
        LOOKUP_FAILED = fail;
    }

    /** Whether all private lookups into {@code NetworkZombiePacker} resolved. */
    public static Throwable lookupFailed() {
        return LOOKUP_FAILED;
    }

    // Telemetry counters (safe across worker threads).
    private static final AtomicLong TICKS = new AtomicLong();
    private static final AtomicLong CONNS_PACKED = new AtomicLong();
    private static final AtomicLong ZOMBIES_ENCODED = new AtomicLong();
    private static final AtomicLong ARENA_HITS = new AtomicLong();
    private static final AtomicLong ARENA_BYTES_SAVED = new AtomicLong();
    private static final AtomicLong PARALLEL_TICKS = new AtomicLong();
    private static final AtomicLong REQ_DEDUP_HITS = new AtomicLong();
    private static final AtomicLong VERIFY_CHECKED = new AtomicLong();
    private static final AtomicLong VERIFY_DIFFERED = new AtomicLong();

    // Persistent warm worker pool (lazy init).
    private static volatile ExecutorService pool;
    private static volatile int poolThreads;

    // Coordinator-only reusable arrays (main thread only; zero allocs in steady state).
    private static UdpConnection[] connSnap = new UdpConnection[256];
    private static List<Short>[] connToSend = allocShortListArray(256);
    private static boolean[] connHasExtra = new boolean[256];
    private static boolean[] connSent = new boolean[256];
    private static int[] connReqOff = new int[256];
    private static int[] connReqLen = new int[256];
    private static IsoZombie[] reqFlat = new IsoZombie[1024];

    // O(1) generation-stamped request dedup table (replaces O(N^2) LinkedList.contains).
    private static final int[] REQ_SEEN_GEN = new int[65536];
    private static int reqSeenGen = 1;

    // Pre-boxed Short cache for all 65,536 online IDs (eliminates millions of Short.valueOf allocs/sec).
    private static final Short[] SHORT_CACHE = new Short[65536];
    static {
        for (int i = 0; i < 65536; i++) {
            SHORT_CACHE[i] = Short.valueOf((short) i);
        }
    }

    // Coordinator-built flat snapshot of zombiesProcessing + 2D spatial grid.
    private static IsoZombie[] procZ = new IsoZombie[1024];
    private static float[] procX = new float[1024];
    private static float[] procY = new float[1024];
    private static UdpConnection[] procOwner = new UdpConnection[1024];
    private static short[] procId = new short[1024];
    private static int[] gridNext = new int[1024];
    private static final int[] GRID_HEAD = new int[GRID_BUCKETS];
    private static final int[] GRID_HEAD_GEN = new int[GRID_BUCKETS];
    private static int gridGen = 1;

    // Snapshot of deleted zombies for lock-free worker reads.
    private static short[] delId = new short[64];
    private static float[] delX = new float[64];
    private static float[] delY = new float[64];
    private static int delCount;

    // Shared Wire Arena (pre-encoded once per unique zombie per tick).
    public static final class WireArena {
        private byte[] buf;
        private ByteBuffer bb;
        private ByteBufferWriter bbw;
        private final int[] off = new int[65536];
        private final int[] len = new int[65536];
        private final int[] gen = new int[65536];
        private int curGen = 1;
        private int pos = 0;

        public WireArena(int initialBytes) {
            this.buf = new byte[Math.max(4096, initialBytes)];
            this.bb = ByteBuffer.wrap(this.buf);
            this.bbw = new ByteBufferWriter(this.bb);
        }

        public void beginTick() {
            pos = 0;
            if (++curGen == 0) {
                Arrays.fill(gen, 0);
                curGen = 1;
            }
        }

        private void ensureFree(int need) {
            if (pos + need <= buf.length) {
                return;
            }
            int nextCap = buf.length;
            while (nextCap - pos < need) {
                nextCap <<= 1;
            }
            buf = Arrays.copyOf(buf, nextCap);
            bb = ByteBuffer.wrap(buf);
            bbw = new ByteBufferWriter(bb);
        }

        /** Encodes {@code zp} once into the arena for {@code onlineId}; returns encoded byte length. */
        public int encode(short onlineId, ZombiePacket zp) {
            int slot = onlineId & 0xFFFF;
            if (gen[slot] == curGen) {
                return len[slot];
            }
            ensureFree(MAX_ZOMBIE_PACKET_BYTES);
            bb.limit(buf.length);
            bb.position(pos);
            zp.write(bbw);
            int end = bb.position();
            int n = end - pos;
            off[slot] = pos;
            len[slot] = n;
            gen[slot] = curGen;
            pos = end;
            return n;
        }

        /** Encodes {@code zp} unconditionally (overwriting any prior entry for {@code onlineId} this tick). */
        public int encodeOverwrite(short onlineId, ZombiePacket zp) {
            int slot = onlineId & 0xFFFF;
            ensureFree(MAX_ZOMBIE_PACKET_BYTES);
            bb.limit(buf.length);
            bb.position(pos);
            zp.write(bbw);
            int end = bb.position();
            int n = end - pos;
            off[slot] = pos;
            len[slot] = n;
            gen[slot] = curGen;
            pos = end;
            return n;
        }

        public boolean has(short onlineId) {
            return gen[onlineId & 0xFFFF] == curGen;
        }

        public int offsetOf(short onlineId) {
            return off[onlineId & 0xFFFF];
        }

        public int lengthOf(short onlineId) {
            return len[onlineId & 0xFFFF];
        }

        public byte[] buffer() {
            return buf;
        }

        public int bytesUsed() {
            return pos;
        }

        /** Copies the pre-encoded zombie bytes into {@code dst}; returns byte count copied. */
        public int emitTo(short onlineId, ByteBufferWriter dst) {
            int slot = onlineId & 0xFFFF;
            int o = off[slot];
            int l = len[slot];
            if (!corruptArenaByte) {
                dst.bb.put(buf, o, l);
            } else {
                // Negative control: flip bit 0 of the last byte so verification catches it.
                if (l > 1) {
                    dst.bb.put(buf, o, l - 1);
                }
                dst.bb.put((byte) (buf[o + l - 1] ^ 0x01));
            }
            return l;
        }
    }

    private static final WireArena ARENA = new WireArena(256 * 1024);

    /** Per-worker scratch buffers (zero allocations across ticks). */
    static final class WorkerScratch {
        long[] bits = new long[64];
        short[] delScratch = new short[64];
        final byte[] verifyBuf = new byte[MAX_ZOMBIE_PACKET_BYTES];
        final ByteBuffer verifyBb = ByteBuffer.wrap(verifyBuf);
        final ByteBufferWriter verifyBbw = new ByteBufferWriter(verifyBb);
        final float[] boxes = new float[8 * 4]; // up to 8 (minX, maxX, minY, maxY) boxes
        int[] selectedIdx = new int[512];

        void ensureBits(int words) {
            if (bits.length < words) {
                bits = new long[Math.max(words, bits.length << 1)];
            }
        }

        void ensureDel(int n) {
            if (delScratch.length < n) {
                delScratch = new short[Math.max(n, delScratch.length << 1)];
            }
        }

        void ensureSelected(int n) {
            if (selectedIdx.length < n) {
                selectedIdx = new int[Math.max(n, selectedIdx.length << 1)];
            }
        }
    }

    private static final ThreadLocal<WorkerScratch> SCRATCH = ThreadLocal.withInitial(WorkerScratch::new);

    private ParallelPacker() {}

    @SuppressWarnings("unchecked")
    private static List<Short>[] allocShortListArray(int n) {
        return (List<Short>[]) new List<?>[n];
    }

    static int defaultThreads() {
        int cpus = Runtime.getRuntime().availableProcessors();
        return Math.max(4, Math.min(12, cpus));
    }

    private static int parseThreads(String s) {
        if (s == null || s.isEmpty()) {
            return 0;
        }
        try {
            int v = Integer.parseInt(s.trim());
            return v > 0 ? Math.min(32, v) : 0;
        } catch (NumberFormatException e) {
            return 0;
        }
    }

    private static int parseMinConns(String s) {
        if (s == null || s.isEmpty()) {
            return 8;
        }
        try {
            return Math.max(1, Integer.parseInt(s.trim()));
        } catch (NumberFormatException e) {
            return 8;
        }
    }

    private static int targetThreads() {
        int c = configuredThreads;
        return c > 0 ? c : defaultThreads();
    }

    private static ExecutorService getPool(int threads) {
        ExecutorService p = pool;
        if (p != null && !p.isShutdown() && poolThreads == threads) {
            return p;
        }
        synchronized (ParallelPacker.class) {
            p = pool;
            if (p != null && !p.isShutdown() && poolThreads == threads) {
                return p;
            }
            if (p != null) {
                p.shutdown();
            }
            AtomicInteger id = new AtomicInteger(1);
            pool = Executors.newFixedThreadPool(threads, r -> {
                Thread t = new Thread(r, "knox-packer-" + id.getAndIncrement());
                t.setDaemon(true);
                return t;
            });
            poolThreads = threads;
            return pool;
        }
    }

    static int fastfloor(float f) {
        int i = (int) f;
        return f < i ? i - 1 : i;
    }

    static int cellHash(int cx, int cy) {
        int h = cx * 0x9E3779B9 ^ (cy * 0x85EBCA6B);
        return (h ^ (h >>> 16)) & GRID_MASK;
    }

    /**
     * Redirect target for {@code NetworkZombiePacker.postupdate()V} inside
     * {@code ServerMap.postupdate()V}.
     */
    @SuppressWarnings("unchecked")
    public static void postupdate(NetworkZombiePacker packer) {
        if (!on || packer == null || LOOKUP_FAILED != null || GameServer.udpEngine == null) {
            if (packer != null) {
                packer.postupdate();
            }
            return;
        }
        try {
            runPostupdate(packer);
        } catch (Throwable t) {
            DebugType.General.printException(t, LogSeverity.Error);
        }
    }

    @SuppressWarnings("unchecked")
    private static void runPostupdate(NetworkZombiePacker packer) throws Throwable {
        TICKS.incrementAndGet();

        // 1. Stock updateAuth() (composes cleanly with Wall 0g AuthRedirect).
        MH_UPDATE_AUTH.invokeExact(packer);

        final HashSet<IsoZombie> zombiesReceived = (HashSet<IsoZombie>) MH_Z_RECEIVED.invokeExact(packer);
        final ArrayList<IsoZombie> zombiesProcessing = (ArrayList<IsoZombie>) MH_Z_PROCESSING.invokeExact(packer);
        final ArrayList<NetworkZombiePacker.DeletedZombie> zombiesDeleted =
                (ArrayList<NetworkZombiePacker.DeletedZombie>) MH_Z_DELETED.invokeExact(packer);
        final ArrayList<NetworkZombiePacker.DeletedZombie> zombiesDeletedForSending =
                (ArrayList<NetworkZombiePacker.DeletedZombie>) MH_Z_DELETED_SEND.invokeExact(packer);
        final HashSet<IConnection> extraUpdate = (HashSet<IConnection>) MH_EXTRA_UPDATE.invokeExact(packer);
        final UpdateLimit reliableLimit = (UpdateLimit) MH_RELIABLE_LIMIT.invokeExact(packer);

        // 2. Snapshot received and deleted lists under the exact stock monitors.
        synchronized (zombiesReceived) {
            zombiesProcessing.clear();
            zombiesProcessing.addAll(zombiesReceived);
            zombiesReceived.clear();
        }
        synchronized (zombiesDeleted) {
            zombiesDeletedForSending.clear();
            zombiesDeletedForSending.addAll(zombiesDeleted);
            zombiesDeleted.clear();
        }

        // Snapshot deleted zombies into flat primitive arrays for lock-free parallel reads.
        int dCount = zombiesDeletedForSending.size();
        delCount = dCount;
        if (dCount > 0) {
            if (delId.length < dCount) {
                int cap = Math.max(dCount, delId.length << 1);
                delId = new short[cap];
                delX = new float[cap];
                delY = new float[cap];
            }
            for (int i = 0; i < dCount; i++) {
                NetworkZombiePacker.DeletedZombie dz = zombiesDeletedForSending.get(i);
                delId[i] = dz.onlineId;
                delX[i] = dz.x;
                delY[i] = dz.y;
            }
        }

        // 3. Snapshot connected UdpConnections & run coordinator-side auth/ZombieList/request drain.
        final List<UdpConnection> rawConns = GameServer.udpEngine.connections;
        final int rawCount = rawConns.size();
        if (rawCount == 0) {
            return;
        }
        if (connSnap.length < rawCount) {
            int cap = Math.max(rawCount, connSnap.length << 1);
            connSnap = new UdpConnection[cap];
            connToSend = allocShortListArray(cap);
            connHasExtra = new boolean[cap];
            connSent = new boolean[cap];
            connReqOff = new int[cap];
            connReqLen = new int[cap];
        }

        final NetworkZombieManager nzm = NetworkZombieManager.getInstance();
        final NetworkZombieList zReqList = packer.zombiesRequest;
        final Map<IConnection, List<Short>> zombiesToSend = packer.zombiesToSend;
        final var zombieMap = ServerMap.instance != null ? ServerMap.instance.zombieMap : null;

        int activeCount = 0;
        int reqTotal = 0;
        for (int i = 0; i < rawCount; i++) {
            UdpConnection conn = rawConns.get(i);
            if (conn == null || !conn.isFullyConnected()) {
                continue;
            }
            int ci = activeCount++;
            connSnap[ci] = conn;
            connSent[ci] = false;
            connHasExtra[ci] = extraUpdate.contains(conn);

            // Stock ZombieList auth hash check + send.
            ZombieListPacket zlp = (ZombieListPacket) conn.getPacket(PacketTypes.PacketType.ZombieList);
            int hash = nzm.getZombieAuth(conn, zlp);
            boolean hashChanged = conn.getZombieListHash() != hash;
            boolean refreshDue = !zlp.zombiesAuth.isEmpty() && conn.zombieListRefresh.Check();

            List<Short> toSend = zombiesToSend.get(conn);
            if (toSend == null) {
                toSend = new ArrayList<>();
                zombiesToSend.put(conn, toSend);
            } else {
                toSend.clear();
            }
            toSend.addAll(zlp.zombiesAuth);
            connToSend[ci] = toSend;

            NetworkZombieList.NetworkZombie reqEntry = zReqList.getNetworkZombie(conn);
            if (hashChanged || refreshDue) {
                conn.setZombieListHash(hash);
                conn.zombieListRefresh.Reset();
                ByteBufferWriter bbw = conn.startPacket();
                PacketTypes.PacketType.ZombieList.doPacket(bbw);
                zlp.write(bbw);
                PacketTypes.PacketType.ZombieList.send(conn);

                if (hashChanged && zombieMap != null && !zlp.zombiesAuth.isEmpty()) {
                    // O(1) generation-stamped dedup instead of stock O(N^2) LinkedList.contains.
                    LinkedList<IsoZombie> q = reqEntry.zombies;
                    int seenGen = nextReqSeenGen();
                    for (IsoZombie existing : q) {
                        if (existing != null && existing.onlineId != -1) {
                            REQ_SEEN_GEN[existing.onlineId & 0xFFFF] = seenGen;
                        }
                    }
                    ArrayList<Short> authIds = zlp.zombiesAuth;
                    for (int k = 0, an = authIds.size(); k < an; k++) {
                        short id = authIds.get(k);
                        IsoZombie z = zombieMap.get(id);
                        if (z != null && z.onlineId != -1) {
                            int slot = z.onlineId & 0xFFFF;
                            if (REQ_SEEN_GEN[slot] != seenGen) {
                                REQ_SEEN_GEN[slot] = seenGen;
                                q.add(z);
                            } else {
                                REQ_DEDUP_HITS.incrementAndGet();
                            }
                        }
                    }
                }
            }

            // Drain up to 300 requested zombies for this connection and refresh zombiePacket.set(z)
            // in exact stock order before the Wire Arena is frozen for parallel workers.
            connReqOff[ci] = reqTotal;
            int drained = 0;
            LinkedList<IsoZombie> reqQ = reqEntry.zombies;
            while (!reqQ.isEmpty() && drained < MAX_REQUEST_PER_CONN) {
                IsoZombie z = reqQ.poll();
                z.zombiePacket.set(z);
                if (z.onlineId == -1) {
                    continue;
                }
                z.zombiePacketUpdated = false;
                if (reqTotal == reqFlat.length) {
                    reqFlat = Arrays.copyOf(reqFlat, reqFlat.length << 1);
                }
                reqFlat[reqTotal++] = z;
                drained++;
            }
            connReqLen[ci] = drained;
        }

        if (activeCount == 0) {
            return;
        }

        // 4. Build flat primitive spatial grid over zombiesProcessing & pre-encode Wire Arena ONCE.
        final int procCount = zombiesProcessing.size();
        if (procZ.length < procCount) {
            int cap = Math.max(procCount, procZ.length << 1);
            procZ = new IsoZombie[cap];
            procX = new float[cap];
            procY = new float[cap];
            procOwner = new UdpConnection[cap];
            procId = new short[cap];
            gridNext = new int[cap];
        }

        if (++gridGen == 0) {
            Arrays.fill(GRID_HEAD_GEN, 0);
            gridGen = 1;
        }
        final int curGridGen = gridGen;

        ARENA.beginTick();
        int encodedThisTick = 0;

        // First encode drained requested zombies (their zombiePacket was freshly refreshed via set(z)).
        for (int i = 0; i < reqTotal; i++) {
            IsoZombie z = reqFlat[i];
            if (!ARENA.has(z.onlineId)) {
                ARENA.encode(z.onlineId, z.zombiePacket);
                encodedThisTick++;
            }
        }

        // Snapshot zombiesProcessing into flat arrays, insert into 2D grid, and pre-encode into Wire Arena.
        int validProc = 0;
        for (int i = 0; i < procCount; i++) {
            IsoZombie z = zombiesProcessing.get(i);
            if (z == null) {
                continue;
            }
            short oid = z.onlineId;
            if (oid == -1) {
                continue;
            }
            UdpConnection owner = z.getOwner();
            if (owner == null) {
                continue;
            }
            float x = z.getX();
            float y = z.getY();
            int idx = validProc++;
            procZ[idx] = z;
            procX[idx] = x;
            procY[idx] = y;
            procOwner[idx] = owner;
            procId[idx] = oid;

            int cx = fastfloor(x) >> CELL_SHIFT;
            int cy = fastfloor(y) >> CELL_SHIFT;
            int b = cellHash(cx, cy);
            if (GRID_HEAD_GEN[b] != curGridGen) {
                GRID_HEAD_GEN[b] = curGridGen;
                GRID_HEAD[b] = -1;
            }
            gridNext[idx] = GRID_HEAD[b];
            GRID_HEAD[b] = idx;

            if (!ARENA.has(oid)) {
                ARENA.encode(oid, z.zombiePacket);
                encodedThisTick++;
            }
            // Stock getZombieData clears zombiePacketUpdated when queued; mark once.
            z.zombiePacketUpdated = false;
        }
        ZOMBIES_ENCODED.addAndGet(encodedThisTick);

        // 5. Fan out across connections (parallel work-stealing pool when activeCount >= parallelMinConns).
        final int finalActive = activeCount;
        final int finalValidProc = validProc;
        final int threads = targetThreads();

        if (finalActive >= parallelMinConns && threads > 1) {
            PARALLEL_TICKS.incrementAndGet();
            final int workers = Math.min(threads, finalActive);
            final AtomicInteger cursor = new AtomicInteger(0);
            final CountDownLatch latch = new CountDownLatch(workers);
            final ExecutorService exec = getPool(threads);
            final int chunk = Math.max(1, Math.min(8, finalActive / (workers * 4) + 1));

            for (int w = 0; w < workers; w++) {
                exec.execute(() -> {
                    try {
                        WorkerScratch s = SCRATCH.get();
                        for (;;) {
                            int start = cursor.getAndAdd(chunk);
                            if (start >= finalActive) {
                                break;
                            }
                            int end = Math.min(start + chunk, finalActive);
                            for (int ci = start; ci < end; ci++) {
                                packOneConnection(ci, finalValidProc, curGridGen, reliableLimit, s);
                            }
                        }
                    } catch (Throwable t) {
                        DebugType.General.printException(t, LogSeverity.Error);
                    } finally {
                        latch.countDown();
                    }
                });
            }
            try {
                latch.await();
            } catch (InterruptedException ie) {
                Thread.currentThread().interrupt();
            }
        } else {
            WorkerScratch s = SCRATCH.get();
            for (int ci = 0; ci < finalActive; ci++) {
                packOneConnection(ci, finalValidProc, curGridGen, reliableLimit, s);
            }
        }

        // 6. Coordinator cleanup: remove extraUpdate entries for connections that sent,
        // and null out object references so GC never retains dead zombies/connections.
        for (int ci = 0; ci < finalActive; ci++) {
            if (connSent[ci] && connHasExtra[ci]) {
                extraUpdate.remove(connSnap[ci]);
            }
            connSnap[ci] = null;
            connToSend[ci] = null;
        }
        for (int i = 0; i < reqTotal; i++) {
            reqFlat[i] = null;
        }
        for (int i = 0; i < validProc; i++) {
            procZ[i] = null;
            procOwner[i] = null;
        }
    }

    private static int nextReqSeenGen() {
        if (++reqSeenGen == 0) {
            Arrays.fill(REQ_SEEN_GEN, 0);
            reqSeenGen = 1;
        }
        return reqSeenGen;
    }

    private static void packOneConnection(
            int ci,
            int validProc,
            int curGridGen,
            UpdateLimit reliableLimit,
            WorkerScratch s) {
        final UdpConnection conn = connSnap[ci];
        CONNS_PACKED.incrementAndGet();

        // A. Deleted zombies (direct write, zero Object[] / Short boxing).
        final int dCount = delCount;
        if (dCount > 0) {
            s.ensureDel(dCount);
            int matchedDel = 0;
            for (int i = 0; i < dCount; i++) {
                if (conn.isRelevantTo(delX[i], delY[i])) {
                    s.delScratch[matchedDel++] = delId[i];
                }
            }
            // Note: stock ZombieDeleteOnClientPacket always sends even if 0 matched (wait: INetworkPacket.send
            // writes count = 0 when zombiesDeletedForSending is non-empty! Match stock byte-for-byte!).
            ByteBufferWriter dbbw = conn.startPacket();
            PacketTypes.PacketType.ZombieDeleteOnClient.doPacket(dbbw);
            dbbw.putShort(matchedDel);
            for (int i = 0; i < matchedDel; i++) {
                dbbw.putShort(s.delScratch[i]);
            }
            PacketTypes.PacketType.ZombieDeleteOnClient.send(conn);
        }

        // B. Select relevant zombies from zombiesProcessing in exact stock index order.
        final int reqOff = connReqOff[ci];
        final int reqLen = connReqLen[ci];
        int procMatched = 0;

        if (validProc > 0) {
            procMatched = selectRelevantIndices(conn, validProc, curGridGen, s);
            if (procMatched > 0) {
                List<Short> toSend = connToSend[ci];
                int[] sel = s.selectedIdx;
                for (int k = 0; k < procMatched; k++) {
                    toSend.add(SHORT_CACHE[procId[sel[k]] & 0xFFFF]);
                }
            }
        }

        final int totalZombies = reqLen + procMatched;
        if (totalZombies <= 0 && !conn.timerSendZombie.check() && !connHasExtra[ci]) {
            return;
        }

        connSent[ci] = true;
        conn.timerSendZombie.reset(3800L);

        final boolean reliable;
        synchronized (reliableLimit) {
            reliable = reliableLimit.Check();
        }
        final PacketTypes.PacketType pt = reliable
                ? PacketTypes.PacketType.ZombieSynchronizationReliable
                : PacketTypes.PacketType.ZombieSynchronizationUnreliable;

        // C. Emit ZombieSynchronizationPacket directly from the pre-encoded Wire Arena.
        ByteBufferWriter bbw = conn.startPacket();
        try {
            pt.doPacket(bbw);
            bbw.putBoolean(conn.isNeighborPlayer());
            bbw.putShort(totalZombies);

            long hitsLocal = 0;
            long bytesLocal = 0;

            for (int i = 0; i < reqLen; i++) {
                IsoZombie z = reqFlat[reqOff + i];
                int n = emitChecked(z.onlineId, z.zombiePacket, bbw, s);
                hitsLocal++;
                bytesLocal += n;
            }
            final int[] sel = s.selectedIdx;
            for (int i = 0; i < procMatched; i++) {
                int idx = sel[i];
                int n = emitChecked(procId[idx], procZ[idx].zombiePacket, bbw, s);
                hitsLocal++;
                bytesLocal += n;
            }

            if (hitsLocal > 0) {
                ARENA_HITS.addAndGet(hitsLocal);
                ARENA_BYTES_SAVED.addAndGet(bytesLocal);
            }
            pt.send(conn);
        } catch (Throwable t) {
            conn.cancelPacket();
            throw t;
        }
    }

    private static int emitChecked(short onlineId, ZombiePacket zp, ByteBufferWriter dst, WorkerScratch s) {
        int startPos = dst.bb.position();
        int n = ARENA.emitTo(onlineId, dst);
        if (verify && zp != null) {
            VERIFY_CHECKED.incrementAndGet();
            s.verifyBb.clear();
            zp.write(s.verifyBbw);
            int expectedLen = s.verifyBb.position();
            if (expectedLen != n) {
                VERIFY_DIFFERED.incrementAndGet();
            } else {
                byte[] expected = s.verifyBuf;
                for (int i = 0; i < n; i++) {
                    if (dst.bb.get(startPos + i) != expected[i]) {
                        VERIFY_DIFFERED.incrementAndGet();
                        break;
                    }
                }
            }
        }
        return n;
    }

    /**
     * Queries the read-only spatial grid for zombies matching {@code conn.RelevantTo(x, y, range)}
     * and {@code owner != conn}, returning their {@code proc*} indices in ascending stock order.
     */
    private static int selectRelevantIndices(
            UdpConnection conn,
            int validProc,
            int curGridGen,
            WorkerScratch s) {
        final float range = (float) (((int) conn.getRelevantRange() - 2) * 10);
        final Vector3[] connectArea = conn.connectArea;
        final Vector3[] releventPos = conn.releventPos;

        int boxCount = 0;
        long totalCells = 0;
        boolean fallbackLinear = Float.isNaN(range);
        final float[] boxes = s.boxes;

        if (!fallbackLinear && connectArea != null) {
            int len = Math.min(4, connectArea.length);
            for (int i = 0; i < len; i++) {
                Vector3 c = connectArea[i];
                if (c != null) {
                    int z = (int) c.z;
                    float half = (float) (z / 2);
                    int x0 = fastfloor(c.x - half) * 8;
                    int y0 = fastfloor(c.y - half) * 8;
                    int span = z * 8;
                    if (span > 0) {
                        int base = boxCount * 4;
                        float minX = x0 - POS_SLACK;
                        float maxX = (x0 + span) + POS_SLACK;
                        float minY = y0 - POS_SLACK;
                        float maxY = (y0 + span) + POS_SLACK;
                        boxes[base] = minX;
                        boxes[base + 1] = maxX;
                        boxes[base + 2] = minY;
                        boxes[base + 3] = maxY;
                        boxCount++;
                        totalCells += cellCount(minX, maxX, minY, maxY);
                    }
                }
            }
        }
        if (!fallbackLinear && releventPos != null && range >= 0.0f) {
            int len = Math.min(4, releventPos.length);
            float h = range + POS_SLACK;
            for (int i = 0; i < len; i++) {
                Vector3 p = releventPos[i];
                if (p != null) {
                    int base = boxCount * 4;
                    float minX = p.x - h;
                    float maxX = p.x + h;
                    float minY = p.y - h;
                    float maxY = p.y + h;
                    boxes[base] = minX;
                    boxes[base + 1] = maxX;
                    boxes[base + 2] = minY;
                    boxes[base + 3] = maxY;
                    boxCount++;
                    totalCells += cellCount(minX, maxX, minY, maxY);
                }
            }
        }

        if (!fallbackLinear && boxCount == 0) {
            return 0;
        }

        // If bounding boxes span too many cells (or small procCount), linear scan over flat arrays is faster.
        if (fallbackLinear || totalCells > MAX_CELLS_PER_CONN || validProc <= 32) {
            int out = 0;
            for (int idx = 0; idx < validProc; idx++) {
                if (procOwner[idx] != conn && conn.RelevantTo(procX[idx], procY[idx], range)) {
                    s.ensureSelected(out + 1);
                    s.selectedIdx[out++] = idx;
                }
            }
            return out;
        }

        // Bitset collection from grid cells -> branch-free ascending index scan (exact stock order).
        final int words = (validProc + 63) >>> 6;
        s.ensureBits(words);
        final long[] bits = s.bits;
        int minWord = words;
        int maxWord = -1;

        for (int bi = 0; bi < boxCount; bi++) {
            int base = bi * 4;
            int cx0 = fastfloor(boxes[base]) >> CELL_SHIFT;
            int cx1 = fastfloor(boxes[base + 1]) >> CELL_SHIFT;
            int cy0 = fastfloor(boxes[base + 2]) >> CELL_SHIFT;
            int cy1 = fastfloor(boxes[base + 3]) >> CELL_SHIFT;
            for (int cy = cy0; cy <= cy1; cy++) {
                for (int cx = cx0; cx <= cx1; cx++) {
                    int b = cellHash(cx, cy);
                    if (GRID_HEAD_GEN[b] != curGridGen) {
                        continue;
                    }
                    for (int idx = GRID_HEAD[b]; idx != -1; idx = gridNext[idx]) {
                        int w = idx >>> 6;
                        long mask = 1L << idx;
                        if ((bits[w] & mask) != 0L) {
                            continue;
                        }
                        if (procOwner[idx] != conn && conn.RelevantTo(procX[idx], procY[idx], range)) {
                            bits[w] |= mask;
                            if (w < minWord) minWord = w;
                            if (w > maxWord) maxWord = w;
                        }
                    }
                }
            }
        }

        if (maxWord < minWord) {
            return 0;
        }
        int out = 0;
        for (int w = minWord; w <= maxWord; w++) {
            long word = bits[w];
            if (word == 0L) {
                continue;
            }
            bits[w] = 0L;
            int baseIdx = w << 6;
            while (word != 0L) {
                int idx = baseIdx + Long.numberOfTrailingZeros(word);
                word &= word - 1L;
                s.ensureSelected(out + 1);
                s.selectedIdx[out++] = idx;
            }
        }
        return out;
    }

    private static long cellCount(float minX, float maxX, float minY, float maxY) {
        long dx = (long) (fastfloor(maxX) >> CELL_SHIFT) - (long) (fastfloor(minX) >> CELL_SHIFT) + 1L;
        long dy = (long) (fastfloor(maxY) >> CELL_SHIFT) - (long) (fastfloor(minY) >> CELL_SHIFT) + 1L;
        if (dx <= 0 || dy <= 0) return 0;
        return dx * dy;
    }

    /**
     * Offline multi-core benchmark & equivalence driver: packs {@code conns} connections from
     * pre-populated {@code zombies} (each with a real {@code ZombiePacket}) into per-connection
     * {@code ByteBuffer}s, using the exact same Wire Arena + parallel work-stealing pool.
     */
    public static int packBatchOffline(
            ZombiePacket[] packets,
            short[] onlineIds,
            int[][] connSelection,
            boolean[] neighborFlags,
            ByteBuffer[] outBufs,
            boolean useArena,
            int workers) {
        final int numConns = connSelection.length;
        final WireArena localArena = useArena ? ARENA : null;
        if (useArena) {
            localArena.beginTick();
            for (int i = 0; i < packets.length; i++) {
                localArena.encode(onlineIds[i], packets[i]);
            }
        }
        final AtomicInteger totalBytes = new AtomicInteger();
        if (workers > 1 && numConns >= 2) {
            final int wCount = Math.min(workers, numConns);
            final AtomicInteger cursor = new AtomicInteger(0);
            final CountDownLatch latch = new CountDownLatch(wCount);
            final ExecutorService exec = getPool(workers);
            final int chunk = Math.max(1, Math.min(8, numConns / (wCount * 4) + 1));
            for (int w = 0; w < wCount; w++) {
                exec.execute(() -> {
                    int localBytes = 0;
                    try {
                        for (;;) {
                            int start = cursor.getAndAdd(chunk);
                            if (start >= numConns) break;
                            int end = Math.min(start + chunk, numConns);
                            for (int ci = start; ci < end; ci++) {
                                localBytes += packOfflineOne(
                                        packets, onlineIds, connSelection[ci], neighborFlags[ci], outBufs[ci], localArena);
                            }
                        }
                        totalBytes.addAndGet(localBytes);
                    } finally {
                        latch.countDown();
                    }
                });
            }
            try {
                latch.await();
            } catch (InterruptedException ie) {
                Thread.currentThread().interrupt();
            }
        } else {
            int sum = 0;
            for (int ci = 0; ci < numConns; ci++) {
                sum += packOfflineOne(
                        packets, onlineIds, connSelection[ci], neighborFlags[ci], outBufs[ci], localArena);
            }
            totalBytes.set(sum);
        }
        return totalBytes.get();
    }

    private static int packOfflineOne(
            ZombiePacket[] packets,
            short[] onlineIds,
            int[] sel,
            boolean hasNeighbor,
            ByteBuffer dstBb,
            WireArena arena) {
        dstBb.clear();
        ByteBufferWriter bbw = new ByteBufferWriter(dstBb);
        bbw.putBoolean(hasNeighbor);
        bbw.putShort(sel.length);
        if (arena != null) {
            for (int i = 0; i < sel.length; i++) {
                arena.emitTo(onlineIds[sel[i]], bbw);
            }
        } else {
            for (int i = 0; i < sel.length; i++) {
                packets[sel[i]].write(bbw);
            }
        }
        return dstBb.position();
    }

    /**
     * Stats: on, verify, workers, ticks, connsPacked, zombiesEncoded, arenaHits,
     * arenaBytesSavedKB, parallelTicks, reqDedupHits, verifyChecked, verifyDiffered.
     */
    public static void stats(int[] out) {
        long[] v = new long[] {
            on ? 1 : 0,
            verify ? 1 : 0,
            targetThreads(),
            TICKS.get(),
            CONNS_PACKED.get(),
            ZOMBIES_ENCODED.get(),
            ARENA_HITS.get(),
            ARENA_BYTES_SAVED.get() >>> 10,
            PARALLEL_TICKS.get(),
            REQ_DEDUP_HITS.get(),
            VERIFY_CHECKED.get(),
            VERIFY_DIFFERED.get()
        };
        for (int i = 0; i < OUT_LEN && i < out.length; i++) {
            out[i] = (int) Math.min(Integer.MAX_VALUE, v[i]);
        }
    }

    /** For {@code ParallelPackerCheck}: configure without env vars and reset counters. */
    public static void testSet(boolean onVal, boolean verifyVal, int threadsVal) {
        on = onVal;
        verify = verifyVal;
        configuredThreads = threadsVal;
        corruptArenaByte = false;
        TICKS.set(0);
        CONNS_PACKED.set(0);
        ZOMBIES_ENCODED.set(0);
        ARENA_HITS.set(0);
        ARENA_BYTES_SAVED.set(0);
        PARALLEL_TICKS.set(0);
        REQ_DEDUP_HITS.set(0);
        VERIFY_CHECKED.set(0);
        VERIFY_DIFFERED.set(0);
    }

    /** Shuts down the daemon worker pool cleanly (used by checks on exit). */
    public static void shutdown() {
        ExecutorService p = pool;
        if (p != null) {
            p.shutdownNow();
            pool = null;
            poolThreads = 0;
        }
    }
}
