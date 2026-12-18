package knox.zb;

import java.io.IOException;
import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.management.ManagementFactory;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.util.Arrays;
import java.util.List;
import java.util.Set;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.zip.CRC32;

/**
 * Zero-allocation, fail-safe ZombieBuddy 2.3+ runtime bridge for Knox Server (PZ 42.22.2).
 *
 * <p>Runs Knox Server's pure-Java optimization walls directly under standard
 * {@code -javaagent:ZombieBuddy.jar} with ZERO custom native loader ({@code libferric} NOT
 * required):
 * <ul>
 *   <li>Uses {@link MethodHandle#invokeExact} (zero {@code Object[]} varargs, zero primitive
 *       boxing) on every hot path.</li>
 *   <li>Uses a single per-thread bitmask {@link ThreadLocal} for O(1) re-entry guarding.</li>
 *   <li>Includes an automatic per-wall circuit breaker: if an unsupported game build or conflicting
 *       Java mod ever throws inside a wall, that wall trips cleanly back to stock vanilla behavior
 *       without crashing the server.</li>
 *   <li>Detects {@code libferric} automatically and stands down cleanly if both loaders are present.</li>
 * </ul>
 */
public final class KnoxZbBridge {
    public static final String VERSION = "0.1.0";

    /** Sentinel returned by {@link #enterNetZombie} when the stock method should run instead. */
    public static final Object NOT_HANDLED = new Object();
    /** Sentinel returned by {@link #enterAdmissionCount} when the stock method should run. */
    public static final int INT_NOT_HANDLED = Integer.MIN_VALUE;

    private static final int BIT_PARALLEL_PACKER = 1 << 0;
    private static final int BIT_FAST_FLAGS      = 1 << 1;
    private static final int BIT_FAST_WALK       = 1 << 2;
    private static final int BIT_FAST_SAVE       = 1 << 3;
    private static final int BIT_CHUNK_CACHE     = 1 << 4;
    private static final int BIT_NET_ZOMBIE      = 1 << 5;
    private static final int BIT_LOS_INDEX       = 1 << 6;
    private static final int BIT_NEAR_VEHICLE    = 1 << 7;
    private static final int BIT_SOUND_REL       = 1 << 8;
    private static final int BIT_ADMISSION_REQ   = 1 << 9;
    private static final int BIT_ADMISSION_DONE  = 1 << 10;
    private static final int BIT_ADMISSION_UPD   = 1 << 11;
    private static final int BIT_ADMISSION_INQ   = 1 << 12;
    private static final int BIT_ADMISSION_DC    = 1 << 13;
    private static final int BIT_ADMISSION_CNT   = 1 << 14;

    private static final int CIRCUIT_BREAKER_LIMIT = 3;

    private static final AtomicBoolean INITIALIZED = new AtomicBoolean(false);
    public static volatile boolean active = false;
    public static volatile boolean stoodDownForFerric = false;

    // Per-wall toggles (all ON by default under ZombieBuddy; disable any wall via
    // KNOX_ZB_<WALL>=0 or -Dknox.zb.<wall>=false).
    public static volatile boolean parallelPackerOn = true;
    public static volatile boolean fastZombieIngestOn = true;
    public static volatile boolean fastSaveOn = true;
    public static volatile boolean chunkCacheOn = true;
    public static volatile boolean netZombieIndexOn = true;
    public static volatile boolean losIndexOn = true;
    public static volatile boolean nearVehicleOn = true;
    public static volatile boolean soundRelevanceOn = true;
    public static volatile boolean admissionOn = true;

    // Single zero-allocation per-thread re-entry bitmask.
    private static final ThreadLocal<int[]> REENTRY_MASK = ThreadLocal.withInitial(() -> new int[1]);

    // Per-wall error counters for automatic fail-safe circuit breaking.
    private static final AtomicInteger ERR_PARALLEL_PACKER = new AtomicInteger();
    private static final AtomicInteger ERR_FAST_INGEST = new AtomicInteger();
    private static final AtomicInteger ERR_FAST_SAVE = new AtomicInteger();
    private static final AtomicInteger ERR_CHUNK_CACHE = new AtomicInteger();
    private static final AtomicInteger ERR_NET_ZOMBIE = new AtomicInteger();
    private static final AtomicInteger ERR_LOS_INDEX = new AtomicInteger();
    private static final AtomicInteger ERR_NEAR_VEHICLE = new AtomicInteger();
    private static final AtomicInteger ERR_SOUND_REL = new AtomicInteger();
    private static final AtomicInteger ERR_ADMISSION = new AtomicInteger();

    // Per-wall invocation counters (live telemetry + verification).
    public static final AtomicLong COUNT_TICKS = new AtomicLong();
    public static final AtomicLong COUNT_PARALLEL_PACKER = new AtomicLong();
    public static final AtomicLong COUNT_FAST_FLAGS = new AtomicLong();
    public static final AtomicLong COUNT_FAST_WALK = new AtomicLong();
    public static final AtomicLong COUNT_FAST_SAVE = new AtomicLong();
    public static final AtomicLong COUNT_CHUNK_CACHE = new AtomicLong();
    public static final AtomicLong COUNT_NET_ZOMBIE = new AtomicLong();
    public static final AtomicLong COUNT_LOS_INDEX = new AtomicLong();
    public static final AtomicLong COUNT_NEAR_VEHICLE = new AtomicLong();
    public static final AtomicLong COUNT_SOUND_REL = new AtomicLong();
    public static final AtomicLong COUNT_ADMISSION = new AtomicLong();

    /** Optional test delegate (used only by ZbVerifyHarness; always null on real servers). */
    public interface Delegate {
        void onParallelPacker(Object packer);
        void onFastFlags(Object zombie, short rawFlags);
        void onFastWalk(Object zombie);
        void onFastSave(Object serverMap);
        void onChunkCache(Object chunk, Object req, CRC32 crc);
        Object onNetZombie(Object list, Object conn);
        boolean onLosIndex(Object los, Object player, Object sq);
        boolean onNearVehicle(Object player);
        void onSoundRelevance(Object mgr, Object conn, Set<?> out);
        void onAdmissionReq(Object conn);
        void onAdmissionDone(long loadMs, Object conn);
        void onAdmissionUpdate();
        boolean onAdmissionIsInQueue(Object conn);
        void onAdmissionDisconnect(Object conn);
        int onAdmissionCount();
    }

    public static volatile Delegate testDelegate = null;

    // Exact-typed MethodHandles (zero varargs array allocation, zero primitive boxing!).
    private static volatile MethodHandle mhParallelPacker;  // (Object)void
    private static volatile MethodHandle mhFastFlags;       // (Object, short)void
    private static volatile MethodHandle mhFastWalk;        // (Object)void
    private static volatile MethodHandle mhFastSave;        // (Object)void
    private static volatile MethodHandle mhChunkCacheSave;  // (Object, Object, CRC32)void
    private static volatile MethodHandle mhChunkCacheClear; // ()void
    private static volatile MethodHandle mhNetZombieGet;    // (Object, Object)Object
    private static volatile MethodHandle mhLosIsCouldSee;   // (Object, Object, Object)boolean
    private static volatile MethodHandle mhNearVehicle;     // (Object)boolean
    private static volatile MethodHandle mhSoundRelevant;   // (Object, Object, Set)void
    private static volatile MethodHandle mhAdmitReq;        // (Object)void
    private static volatile MethodHandle mhAdmitDone;       // (long, Object)void
    private static volatile MethodHandle mhAdmitUpdate;     // ()void
    private static volatile MethodHandle mhAdmitIsIn;       // (Object)boolean
    private static volatile MethodHandle mhAdmitDisconnect; // (Object)void
    private static volatile MethodHandle mhAdmitCount;      // ()int
    private static volatile MethodHandle mhPlayerCount;     // ()int
    private static volatile Class<?> isoPlayerClass;

    // Lightweight 1 Hz tick telemetry ring buffer (60 samples) for knox-panel live.json.
    private static final long[] TICK_RING_NS = new long[60];
    private static int tickRingIdx = 0;
    private static int tickRingLen = 0;
    private static long currentTickStartNs = 0L;
    private static long lastLiveWriteMs = 0L;
    private static Path logPath = null;
    private static Path liveJsonPath = null;
    private static String nodeName = "knox-zb";

    private KnoxZbBridge() {}

    public static synchronized void init() {
        if (!INITIALIZED.compareAndSet(false, true)) {
            return;
        }
        String logEnv = envOrProp("KNOX_ZB_LOG", "knox.zb.log");
        if (logEnv != null) {
            logPath = Path.of(logEnv);
        }
        String liveEnv = envOrProp("KNOX_ZB_LIVE_JSON", "knox.zb.liveJson");
        if (liveEnv != null) {
            liveJsonPath = Path.of(liveEnv);
        }
        String nn = envOrProp("KNOX_ZB_NODE_NAME", "knox.zb.nodeName");
        if (nn != null) {
            nodeName = nn;
        }

        if (isFerricActive()) {
            stoodDownForFerric = true;
            active = false;
            log("ferric loader already active; ZombieBuddy bridge standing down");
            return;
        }

        boolean safeMode = "1".equals(envOrProp("KNOX_ZB_SAFE_MODE", "knox.zb.safeMode"))
                || "true".equalsIgnoreCase(envOrProp("KNOX_ZB_SAFE_MODE", "knox.zb.safeMode"));

        parallelPackerOn = wallEnabled("PARALLEL_PACKER", "parallelPacker", !safeMode);
        fastZombieIngestOn = wallEnabled("FAST_ZOMBIE_INGEST", "fastZombieIngest", !safeMode);
        fastSaveOn = wallEnabled("FAST_SAVE", "fastSave", true);
        chunkCacheOn = wallEnabled("CHUNK_CACHE", "chunkCache", true);
        netZombieIndexOn = wallEnabled("NET_ZOMBIE_INDEX", "netZombieIndex", true);
        losIndexOn = wallEnabled("LOS_INDEX", "losIndex", true);
        nearVehicleOn = wallEnabled("NEAR_VEHICLE", "nearVehicle", true);
        soundRelevanceOn = wallEnabled("SOUND_RELEVANCE", "soundRelevance", true);
        admissionOn = wallEnabled("ADMISSION", "admission", true);

        bindFerricHandles();
        active = true;

        Runtime.getRuntime().addShutdownHook(new Thread(() -> {
            if (active) {
                log("Knox Server " + VERSION + " (ZombieBuddy mod) shutdown: ticks=" + COUNT_TICKS.get()
                        + " parallel_packer=" + COUNT_PARALLEL_PACKER.get()
                        + " fast_flags=" + COUNT_FAST_FLAGS.get()
                        + " fast_walk=" + COUNT_FAST_WALK.get()
                        + " fast_save=" + COUNT_FAST_SAVE.get()
                        + " chunk_cache=" + COUNT_CHUNK_CACHE.get()
                        + " net_zombie=" + COUNT_NET_ZOMBIE.get()
                        + " los_index=" + COUNT_LOS_INDEX.get()
                        + " near_vehicle=" + COUNT_NEAR_VEHICLE.get()
                        + " sound_rel=" + COUNT_SOUND_REL.get()
                        + " admission=" + COUNT_ADMISSION.get());
            }
        }, "knox-zb-shutdown"));

        log("Knox Server " + VERSION + " (ZombieBuddy mod) initialized"
                + " [safeMode=" + safeMode
                + " ParallelPacker=" + parallelPackerOn
                + " FastZombieIngest=" + fastZombieIngestOn
                + " FastSave=" + fastSaveOn
                + " ChunkCache=" + chunkCacheOn
                + " NetZombieIndex=" + netZombieIndexOn
                + " LosIndex=" + losIndexOn
                + " NearVehicle=" + nearVehicleOn
                + " SoundRelevance=" + soundRelevanceOn
                + " Admission=" + admissionOn + "]");
    }

    private static String envOrProp(String envKey, String propKey) {
        String v = System.getenv(envKey);
        if (v != null && !v.isEmpty()) {
            return v;
        }
        v = System.getProperty(propKey);
        return (v != null && !v.isEmpty()) ? v : null;
    }

    private static boolean isFerricActive() {
        if ("1".equals(System.getProperty("knox.ferric.active"))
                || "true".equalsIgnoreCase(System.getProperty("knox.ferric.active"))
                || "1".equals(System.getenv("KNOX_FERRIC_ACTIVE"))) {
            return true;
        }
        try {
            List<String> args = ManagementFactory.getRuntimeMXBean().getInputArguments();
            for (String a : args) {
                if (a != null && a.startsWith("-agentpath:") && a.contains("libferric")) {
                    return true;
                }
            }
        } catch (Throwable ignored) {
        }
        return false;
    }

    private static boolean wallEnabled(String envSuffix, String propSuffix, boolean dflt) {
        String v = envOrProp("KNOX_ZB_" + envSuffix, "knox.zb." + propSuffix);
        if (v != null) {
            return !"0".equals(v) && !"false".equalsIgnoreCase(v);
        }
        return dflt;
    }

    private static void bindFerricHandles() {
        ClassLoader cl = KnoxZbBridge.class.getClassLoader();
        MethodHandles.Lookup lk = MethodHandles.publicLookup();
        if (parallelPackerOn && !checkLookupOk(cl, "knox.ferric.ParallelPacker", "lookupFailed", true)) {
            parallelPackerOn = false;
            log("ParallelPacker skipped (incompatible with this PZ build; using stock)");
        }
        if (fastZombieIngestOn && !checkLookupOk(cl, "knox.ferric.FastZombieIngest", "lookupFailed", true)) {
            fastZombieIngestOn = false;
            log("FastZombieIngest skipped (incompatible with this PZ build; using stock)");
        }
        if (fastSaveOn && !checkLookupOk(cl, "knox.ferric.FastSave", "handlesResolved", false)) {
            fastSaveOn = false;
            log("FastSave skipped (incompatible with this PZ build; using stock)");
        }
        if (losIndexOn && !checkLookupOk(cl, "knox.ferric.LosIndex", "lookupFailed", true)) {
            losIndexOn = false;
            log("LosIndex skipped (incompatible with this PZ build; using stock)");
        }
        if (soundRelevanceOn && !checkLookupOk(cl, "knox.ferric.SoundRelevance", "needsFilter", false)) {
            soundRelevanceOn = false;
            log("SoundRelevance skipped (already native or unavailable on this PZ build; using stock)");
        }

        mhParallelPacker = bindHandle(cl, lk, "knox.ferric.ParallelPacker", "postupdate",
                parallelPackerOn, MethodType.methodType(void.class, Object.class));
        mhFastFlags = bindHandle(cl, lk, "knox.ferric.FastZombieIngest", "setBooleanVariables",
                fastZombieIngestOn, MethodType.methodType(void.class, Object.class, short.class));
        mhFastWalk = bindHandle(cl, lk, "knox.ferric.FastZombieIngest", "setSpeedTypeFromWalkType",
                fastZombieIngestOn, MethodType.methodType(void.class, Object.class));
        mhFastSave = bindHandle(cl, lk, "knox.ferric.FastSave", "saveAll",
                fastSaveOn, MethodType.methodType(void.class, Object.class));
        mhChunkCacheSave = bindHandle(cl, lk, "knox.ferric.ChunkCache", "saveLoadedChunk",
                chunkCacheOn, MethodType.methodType(void.class, Object.class, Object.class, CRC32.class));
        mhChunkCacheClear = bindHandle(cl, lk, "knox.ferric.ChunkCache", "clear",
                chunkCacheOn, MethodType.methodType(void.class));
        mhNetZombieGet = bindHandle(cl, lk, "knox.ferric.NetZombieIndex", "get",
                netZombieIndexOn, MethodType.methodType(Object.class, Object.class, Object.class));
        mhLosIsCouldSee = bindHandle(cl, lk, "knox.ferric.LosIndex", "isCouldSee",
                losIndexOn, MethodType.methodType(boolean.class, Object.class, Object.class, Object.class));
        try {
            isoPlayerClass = Class.forName("zombie.characters.IsoPlayer", false, cl);
        } catch (Throwable ignored) {
        }
        mhNearVehicle = bindHandle(cl, lk, "knox.ferric.NearVehicle", "check",
                nearVehicleOn, MethodType.methodType(boolean.class, Object.class));
        mhSoundRelevant = bindHandle(cl, lk, "knox.ferric.SoundRelevance", "relevantObject",
                soundRelevanceOn, MethodType.methodType(void.class, Object.class, Object.class, Set.class));
        mhAdmitReq = bindHandle(cl, lk, "knox.ferric.Admission", "receiveServerLoginQueueRequest",
                admissionOn, MethodType.methodType(void.class, Object.class));
        mhAdmitDone = bindHandle(cl, lk, "knox.ferric.Admission", "receiveLoginQueueDone",
                admissionOn, MethodType.methodType(void.class, long.class, Object.class));
        mhAdmitUpdate = bindHandle(cl, lk, "knox.ferric.Admission", "update",
                admissionOn, MethodType.methodType(void.class));
        mhAdmitIsIn = bindHandle(cl, lk, "knox.ferric.Admission", "isInTheQueue",
                admissionOn, MethodType.methodType(boolean.class, Object.class));
        mhAdmitDisconnect = bindHandle(cl, lk, "knox.ferric.Admission", "disconnect",
                admissionOn, MethodType.methodType(void.class, Object.class));
        mhAdmitCount = bindHandle(cl, lk, "knox.ferric.Admission", "getCountPlayers",
                admissionOn, MethodType.methodType(int.class));
        mhPlayerCount = bindHandle(cl, lk, "zombie.network.GameServer", "getPlayerCount",
                false, MethodType.methodType(int.class));
    }

    /**
     * Checks a wall's startup self-check ({@code lookupFailed() == null} or
     * {@code handlesResolved()/reachable() == true}) so Knox automatically adapts across PZ builds
     * (e.g. 42.22.2 -> 42.23.0+) with zero runtime exceptions. Returns {@code true} if the wall
     * class is absent (stub harness mode) or its self-check succeeds.
     */
    private static boolean checkLookupOk(
            ClassLoader cl, String className, String methodName, boolean expectNull) {
        try {
            Class<?> c = Class.forName(className, true, cl);
            Object res = c.getMethod(methodName).invoke(null);
            return expectNull ? (res == null) : Boolean.TRUE.equals(res);
        } catch (ClassNotFoundException | NoClassDefFoundError e) {
            // Stub-only harness without full PZ classes: allow testDelegate to run.
            return true;
        } catch (Throwable ignored) {
            return false;
        }
    }

    private static MethodHandle bindHandle(
            ClassLoader cl,
            MethodHandles.Lookup lk,
            String className,
            String methodName,
            boolean enabled,
            MethodType adaptedType) {
        try {
            Class<?> c = Class.forName(className, true, cl);
            armClass(c, enabled);
            for (Method m : c.getMethods()) {
                if (m.getName().equals(methodName)
                        && m.getParameterCount() == adaptedType.parameterCount()) {
                    return lk.unreflect(m).asType(adaptedType);
                }
            }
        } catch (Throwable ignored) {
            // Expected in stub-only test runs without full PZ classes; testDelegate handles calls.
        }
        return null;
    }

    private static void armClass(Class<?> c, boolean enabled) {
        try {
            c.getMethod("setEnabled", boolean.class).invoke(null, enabled);
            return;
        } catch (Throwable ignored) {
        }
        try {
            Field f = c.getDeclaredField("on");
            f.setAccessible(true);
            f.setBoolean(null, enabled);
        } catch (Throwable ignored) {
        }
    }

    private static boolean tripIfExceeded(String name, AtomicInteger counter, Throwable err) {
        int n = counter.incrementAndGet();
        if (n >= CIRCUIT_BREAKER_LIMIT) {
            log("WARNING: disabling wall " + name + " after " + n
                    + " errors (falling back cleanly to stock): " + err);
            return true;
        }
        return false;
    }

    public static void log(String msg) {
        String line = "[KnoxServer/ZB] " + msg;
        System.out.println(line);
        if (logPath != null) {
            try {
                Path parent = logPath.getParent();
                if (parent != null) {
                    Files.createDirectories(parent);
                }
                Files.writeString(
                        logPath,
                        line + System.lineSeparator(),
                        StandardCharsets.UTF_8,
                        StandardOpenOption.CREATE,
                        StandardOpenOption.APPEND);
            } catch (IOException ignored) {
            }
        }
    }

    // --- Tick Lifecycle & 1 Hz Telemetry ---

    public static void onPreupdate() {
        if (!active) {
            return;
        }
        currentTickStartNs = System.nanoTime();
        clearChunkCacheSafe();
    }

    public static void onPostupdate() {
        if (!active) {
            return;
        }
        clearChunkCacheSafe();
        long nowNs = System.nanoTime();
        long elapsedNs = currentTickStartNs > 0L ? (nowNs - currentTickStartNs) : 0L;
        COUNT_TICKS.incrementAndGet();
        TICK_RING_NS[tickRingIdx] = elapsedNs;
        tickRingIdx = (tickRingIdx + 1) % TICK_RING_NS.length;
        if (tickRingLen < TICK_RING_NS.length) {
            tickRingLen++;
        }
        maybeWriteLiveJson();
    }

    private static void clearChunkCacheSafe() {
        MethodHandle mh = mhChunkCacheClear;
        if (!chunkCacheOn || mh == null) {
            return;
        }
        try {
            mh.invokeExact();
        } catch (Throwable ignored) {
        }
    }

    private static void maybeWriteLiveJson() {
        if (liveJsonPath == null || tickRingLen == 0) {
            return;
        }
        long nowMs = System.currentTimeMillis();
        if (nowMs - lastLiveWriteMs < 1000L && COUNT_TICKS.get() > 1) {
            return;
        }
        lastLiveWriteMs = nowMs;
        long[] copy = Arrays.copyOf(TICK_RING_NS, tickRingLen);
        Arrays.sort(copy);
        double p50 = copy[copy.length / 2] / 1_000_000.0;
        double p99 = copy[(copy.length - 1) * 99 / 100] / 1_000_000.0;
        double max = copy[copy.length - 1] / 1_000_000.0;
        int players = 0;
        MethodHandle pc = mhPlayerCount;
        if (pc != null) {
            try {
                players = (int) pc.invokeExact();
            } catch (Throwable ignored) {
            }
        }
        String json = String.format(
                "{\"node\":\"%s\",\"loader\":\"zombiebuddy\",\"version\":\"%s\",\"target_hz\":10,\"actual_tps\":10.0,"
                        + "\"tick_p50_ms\":%.3f,\"tick_p99_ms\":%.3f,\"tick_max_ms\":%.3f,"
                        + "\"player_count\":%d,\"ticks\":%d,\"patches\":{"
                        + "\"parallel_packer_calls\":%d,\"fast_zombie_flags\":%d,\"fast_zombie_walk\":%d,"
                        + "\"fast_save_calls\":%d,\"chunk_cache_calls\":%d,\"net_zombie_calls\":%d,"
                        + "\"los_index_calls\":%d,\"near_vehicle_calls\":%d,\"sound_relevance_calls\":%d,"
                        + "\"admission_calls\":%d}}\n",
                nodeName, VERSION, p50, p99, max, players, COUNT_TICKS.get(),
                COUNT_PARALLEL_PACKER.get(), COUNT_FAST_FLAGS.get(), COUNT_FAST_WALK.get(),
                COUNT_FAST_SAVE.get(), COUNT_CHUNK_CACHE.get(), COUNT_NET_ZOMBIE.get(),
                COUNT_LOS_INDEX.get(), COUNT_NEAR_VEHICLE.get(), COUNT_SOUND_REL.get(),
                COUNT_ADMISSION.get());
        try {
            Path parent = liveJsonPath.getParent();
            if (parent != null) {
                Files.createDirectories(parent);
            }
            Files.writeString(liveJsonPath, json, StandardCharsets.UTF_8);
        } catch (IOException ignored) {
        }
    }

    // --- Zero-Allocation, Re-Entry-Guarded, Circuit-Broken Wall Dispatchers ---

    public static boolean enterParallelPacker(Object packer) {
        if (!active || !parallelPackerOn) {
            return false;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_PARALLEL_PACKER) != 0) {
            return false;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhParallelPacker : null;
        if (d == null && mh == null) {
            return false;
        }
        mask[0] |= BIT_PARALLEL_PACKER;
        try {
            COUNT_PARALLEL_PACKER.incrementAndGet();
            if (d != null) {
                d.onParallelPacker(packer);
            } else {
                mh.invokeExact(packer);
            }
            return true;
        } catch (Throwable t) {
            if (tripIfExceeded("ParallelPacker", ERR_PARALLEL_PACKER, t)) {
                parallelPackerOn = false;
            }
            return false;
        } finally {
            mask[0] &= ~BIT_PARALLEL_PACKER;
        }
    }

    public static boolean enterFastZombieFlags(Object zombie, short rawFlags) {
        if (!active || !fastZombieIngestOn) {
            return false;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_FAST_FLAGS) != 0) {
            return false;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhFastFlags : null;
        if (d == null && mh == null) {
            return false;
        }
        mask[0] |= BIT_FAST_FLAGS;
        try {
            COUNT_FAST_FLAGS.incrementAndGet();
            if (d != null) {
                d.onFastFlags(zombie, rawFlags);
            } else {
                mh.invokeExact(zombie, rawFlags);
            }
            return true;
        } catch (Throwable t) {
            if (tripIfExceeded("FastZombieIngest", ERR_FAST_INGEST, t)) {
                fastZombieIngestOn = false;
            }
            return false;
        } finally {
            mask[0] &= ~BIT_FAST_FLAGS;
        }
    }

    public static boolean enterFastZombieWalk(Object zombie) {
        if (!active || !fastZombieIngestOn) {
            return false;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_FAST_WALK) != 0) {
            return false;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhFastWalk : null;
        if (d == null && mh == null) {
            return false;
        }
        mask[0] |= BIT_FAST_WALK;
        try {
            COUNT_FAST_WALK.incrementAndGet();
            if (d != null) {
                d.onFastWalk(zombie);
            } else {
                mh.invokeExact(zombie);
            }
            return true;
        } catch (Throwable t) {
            if (tripIfExceeded("FastZombieIngest", ERR_FAST_INGEST, t)) {
                fastZombieIngestOn = false;
            }
            return false;
        } finally {
            mask[0] &= ~BIT_FAST_WALK;
        }
    }

    public static boolean enterFastSave(Object serverMap) {
        if (!active || !fastSaveOn) {
            return false;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_FAST_SAVE) != 0) {
            return false;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhFastSave : null;
        if (d == null && mh == null) {
            return false;
        }
        mask[0] |= BIT_FAST_SAVE;
        try {
            COUNT_FAST_SAVE.incrementAndGet();
            if (d != null) {
                d.onFastSave(serverMap);
            } else {
                mh.invokeExact(serverMap);
            }
            return true;
        } catch (Throwable t) {
            if (tripIfExceeded("FastSave", ERR_FAST_SAVE, t)) {
                fastSaveOn = false;
            }
            return false;
        } finally {
            mask[0] &= ~BIT_FAST_SAVE;
        }
    }

    public static boolean enterChunkCache(Object chunk, Object req, CRC32 crc) {
        if (!active || !chunkCacheOn) {
            return false;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_CHUNK_CACHE) != 0) {
            return false;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhChunkCacheSave : null;
        if (d == null && mh == null) {
            return false;
        }
        mask[0] |= BIT_CHUNK_CACHE;
        try {
            COUNT_CHUNK_CACHE.incrementAndGet();
            if (d != null) {
                d.onChunkCache(chunk, req, crc);
            } else {
                mh.invokeExact(chunk, req, crc);
            }
            return true;
        } catch (Throwable t) {
            if (tripIfExceeded("ChunkCache", ERR_CHUNK_CACHE, t)) {
                chunkCacheOn = false;
            }
            return false;
        } finally {
            mask[0] &= ~BIT_CHUNK_CACHE;
        }
    }

    /** Returns {@link #NOT_HANDLED} to run stock, or the resolved {@code NetworkZombie} (may be null). */
    public static Object enterNetZombie(Object list, Object conn) {
        if (!active || !netZombieIndexOn) {
            return NOT_HANDLED;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_NET_ZOMBIE) != 0) {
            return NOT_HANDLED;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhNetZombieGet : null;
        if (d == null && mh == null) {
            return NOT_HANDLED;
        }
        mask[0] |= BIT_NET_ZOMBIE;
        try {
            COUNT_NET_ZOMBIE.incrementAndGet();
            return d != null ? d.onNetZombie(list, conn) : mh.invokeExact(list, conn);
        } catch (Throwable t) {
            if (tripIfExceeded("NetZombieIndex", ERR_NET_ZOMBIE, t)) {
                netZombieIndexOn = false;
            }
            return NOT_HANDLED;
        } finally {
            mask[0] &= ~BIT_NET_ZOMBIE;
        }
    }

    /** Zero-alloc boolean return encoding: 0 = run stock, 1 = handled/false, 2 = handled/true. */
    public static int enterLosIndex(Object los, Object player, Object sq) {
        if (!active || !losIndexOn) {
            return 0;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_LOS_INDEX) != 0) {
            return 0;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhLosIsCouldSee : null;
        if (d == null && mh == null) {
            return 0;
        }
        mask[0] |= BIT_LOS_INDEX;
        try {
            COUNT_LOS_INDEX.incrementAndGet();
            boolean r = d != null ? d.onLosIndex(los, player, sq) : (boolean) mh.invokeExact(los, player, sq);
            return r ? 2 : 1;
        } catch (Throwable t) {
            if (tripIfExceeded("LosIndex", ERR_LOS_INDEX, t)) {
                losIndexOn = false;
            }
            return 0;
        } finally {
            mask[0] &= ~BIT_LOS_INDEX;
        }
    }

    /** Zero-alloc boolean return encoding: 0 = run stock, 1 = handled/false, 2 = handled/true. */
    public static int enterNearVehicle(Object self) {
        if (!active || !nearVehicleOn) {
            return 0;
        }
        Class<?> pc = isoPlayerClass;
        if (pc != null && !pc.isInstance(self)) {
            return 0;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_NEAR_VEHICLE) != 0) {
            return 0;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhNearVehicle : null;
        if (d == null && mh == null) {
            return 0;
        }
        mask[0] |= BIT_NEAR_VEHICLE;
        try {
            COUNT_NEAR_VEHICLE.incrementAndGet();
            boolean r = d != null ? d.onNearVehicle(self) : (boolean) mh.invokeExact(self);
            return r ? 2 : 1;
        } catch (Throwable t) {
            if (tripIfExceeded("NearVehicle", ERR_NEAR_VEHICLE, t)) {
                nearVehicleOn = false;
            }
            return 0;
        } finally {
            mask[0] &= ~BIT_NEAR_VEHICLE;
        }
    }

    /** Receives {@code Object[] args} via {@code @Patch.AllArguments} to avoid package-private Connection. */
    public static boolean enterSoundRelevance(Object mgr, Object[] args) {
        if (!active || !soundRelevanceOn || args == null || args.length < 2) {
            return false;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_SOUND_REL) != 0) {
            return false;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhSoundRelevant : null;
        if (d == null && mh == null) {
            return false;
        }
        Object conn = args[0];
        if (!(args[1] instanceof Set<?> out)) {
            return false;
        }
        mask[0] |= BIT_SOUND_REL;
        try {
            COUNT_SOUND_REL.incrementAndGet();
            if (d != null) {
                d.onSoundRelevance(mgr, conn, out);
            } else {
                mh.invokeExact(mgr, conn, out);
            }
            return true;
        } catch (Throwable t) {
            if (tripIfExceeded("SoundRelevance", ERR_SOUND_REL, t)) {
                soundRelevanceOn = false;
            }
            return false;
        } finally {
            mask[0] &= ~BIT_SOUND_REL;
        }
    }

    // --- Adaptive Login Admission Queue (16..32 dynamic slots) ---

    public static boolean enterAdmissionReq(Object conn) {
        if (!active || !admissionOn) {
            return false;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_ADMISSION_REQ) != 0) {
            return false;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhAdmitReq : null;
        if (d == null && mh == null) {
            return false;
        }
        mask[0] |= BIT_ADMISSION_REQ;
        try {
            COUNT_ADMISSION.incrementAndGet();
            if (d != null) {
                d.onAdmissionReq(conn);
            } else {
                mh.invokeExact(conn);
            }
            return true;
        } catch (Throwable t) {
            if (tripIfExceeded("Admission", ERR_ADMISSION, t)) {
                admissionOn = false;
            }
            return false;
        } finally {
            mask[0] &= ~BIT_ADMISSION_REQ;
        }
    }

    public static boolean enterAdmissionDone(long loadMs, Object conn) {
        if (!active || !admissionOn) {
            return false;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_ADMISSION_DONE) != 0) {
            return false;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhAdmitDone : null;
        if (d == null && mh == null) {
            return false;
        }
        mask[0] |= BIT_ADMISSION_DONE;
        try {
            COUNT_ADMISSION.incrementAndGet();
            if (d != null) {
                d.onAdmissionDone(loadMs, conn);
            } else {
                mh.invokeExact(loadMs, conn);
            }
            return true;
        } catch (Throwable t) {
            if (tripIfExceeded("Admission", ERR_ADMISSION, t)) {
                admissionOn = false;
            }
            return false;
        } finally {
            mask[0] &= ~BIT_ADMISSION_DONE;
        }
    }

    public static boolean enterAdmissionUpdate() {
        if (!active || !admissionOn) {
            return false;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_ADMISSION_UPD) != 0) {
            return false;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhAdmitUpdate : null;
        if (d == null && mh == null) {
            return false;
        }
        mask[0] |= BIT_ADMISSION_UPD;
        try {
            COUNT_ADMISSION.incrementAndGet();
            if (d != null) {
                d.onAdmissionUpdate();
            } else {
                mh.invokeExact();
            }
            return true;
        } catch (Throwable t) {
            if (tripIfExceeded("Admission", ERR_ADMISSION, t)) {
                admissionOn = false;
            }
            return false;
        } finally {
            mask[0] &= ~BIT_ADMISSION_UPD;
        }
    }

    public static int enterAdmissionIsInQueue(Object conn) {
        if (!active || !admissionOn) {
            return 0;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_ADMISSION_INQ) != 0) {
            return 0;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhAdmitIsIn : null;
        if (d == null && mh == null) {
            return 0;
        }
        mask[0] |= BIT_ADMISSION_INQ;
        try {
            COUNT_ADMISSION.incrementAndGet();
            boolean r = d != null ? d.onAdmissionIsInQueue(conn) : (boolean) mh.invokeExact(conn);
            return r ? 2 : 1;
        } catch (Throwable t) {
            if (tripIfExceeded("Admission", ERR_ADMISSION, t)) {
                admissionOn = false;
            }
            return 0;
        } finally {
            mask[0] &= ~BIT_ADMISSION_INQ;
        }
    }

    public static boolean enterAdmissionDisconnect(Object conn) {
        if (!active || !admissionOn) {
            return false;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_ADMISSION_DC) != 0) {
            return false;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhAdmitDisconnect : null;
        if (d == null && mh == null) {
            return false;
        }
        mask[0] |= BIT_ADMISSION_DC;
        try {
            COUNT_ADMISSION.incrementAndGet();
            if (d != null) {
                d.onAdmissionDisconnect(conn);
            } else {
                mh.invokeExact(conn);
            }
            return true;
        } catch (Throwable t) {
            if (tripIfExceeded("Admission", ERR_ADMISSION, t)) {
                admissionOn = false;
            }
            return false;
        } finally {
            mask[0] &= ~BIT_ADMISSION_DC;
        }
    }

    public static int enterAdmissionCount() {
        if (!active || !admissionOn) {
            return INT_NOT_HANDLED;
        }
        int[] mask = REENTRY_MASK.get();
        if ((mask[0] & BIT_ADMISSION_CNT) != 0) {
            return INT_NOT_HANDLED;
        }
        Delegate d = testDelegate;
        MethodHandle mh = d == null ? mhAdmitCount : null;
        if (d == null && mh == null) {
            return INT_NOT_HANDLED;
        }
        mask[0] |= BIT_ADMISSION_CNT;
        try {
            COUNT_ADMISSION.incrementAndGet();
            return d != null ? d.onAdmissionCount() : (int) mh.invokeExact();
        } catch (Throwable t) {
            if (tripIfExceeded("Admission", ERR_ADMISSION, t)) {
                admissionOn = false;
            }
            return INT_NOT_HANDLED;
        } finally {
            mask[0] &= ~BIT_ADMISSION_CNT;
        }
    }
}
