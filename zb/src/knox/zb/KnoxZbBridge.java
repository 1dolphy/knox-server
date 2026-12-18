package knox.zb;

import java.io.IOException;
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
import java.util.concurrent.atomic.AtomicLong;
import java.util.zip.CRC32;

/**
 * Pure-Java ZombieBuddy 2.3+ runtime bridge for Knox Server (Project Zomboid 42.22.2).
 *
 * <p>Runs Knox Server's pure-Java optimization walls directly under standard
 * {@code -javaagent:ZombieBuddy.jar} with ZERO custom native loader ({@code libferric} NOT
 * required). Automatically detects if {@code libferric} is already loaded on the JVM and stands
 * down cleanly to prevent double-patching.
 */
public final class KnoxZbBridge {
    public static final String VERSION = "0.1.0";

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

    // Per-wall re-entry guards (prevent infinite recursion if a fast path falls back to stock).
    private static final ThreadLocal<Boolean> IN_PARALLEL_PACKER = ThreadLocal.withInitial(() -> Boolean.FALSE);
    private static final ThreadLocal<Boolean> IN_FAST_FLAGS = ThreadLocal.withInitial(() -> Boolean.FALSE);
    private static final ThreadLocal<Boolean> IN_FAST_WALK = ThreadLocal.withInitial(() -> Boolean.FALSE);
    private static final ThreadLocal<Boolean> IN_FAST_SAVE = ThreadLocal.withInitial(() -> Boolean.FALSE);
    private static final ThreadLocal<Boolean> IN_CHUNK_CACHE = ThreadLocal.withInitial(() -> Boolean.FALSE);
    private static final ThreadLocal<Boolean> IN_NET_ZOMBIE = ThreadLocal.withInitial(() -> Boolean.FALSE);
    private static final ThreadLocal<Boolean> IN_LOS_INDEX = ThreadLocal.withInitial(() -> Boolean.FALSE);
    private static final ThreadLocal<Boolean> IN_NEAR_VEHICLE = ThreadLocal.withInitial(() -> Boolean.FALSE);
    private static final ThreadLocal<Boolean> IN_SOUND_REL = ThreadLocal.withInitial(() -> Boolean.FALSE);

    // Per-wall invocation counters (for live verification, telemetry, and tests).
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

    // Optional test delegate (used only by ZbVerifyHarness; null in real GameServer).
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
    }

    public static volatile Delegate testDelegate = null;

    // Resolved knox.ferric.* reflective entrypoints (loaded lazily; null if running stub harness).
    private static Method mParallelPacker;
    private static Method mFastFlags;
    private static Method mFastWalk;
    private static Method mFastSave;
    private static Method mChunkCacheSave;
    private static Method mChunkCacheClear;
    private static Method mNetZombieGet;
    private static Method mLosIsCouldSee;
    private static Method mNearVehicleCheck;
    private static Method mSoundRelevant;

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
        String logEnv = System.getenv("KNOX_ZB_LOG");
        if (logEnv == null || logEnv.isEmpty()) {
            logEnv = System.getProperty("knox.zb.log");
        }
        if (logEnv != null && !logEnv.isEmpty()) {
            logPath = Path.of(logEnv);
        }
        String liveEnv = System.getenv("KNOX_ZB_LIVE_JSON");
        if (liveEnv == null || liveEnv.isEmpty()) {
            liveEnv = System.getProperty("knox.zb.liveJson");
        }
        if (liveEnv != null && !liveEnv.isEmpty()) {
            liveJsonPath = Path.of(liveEnv);
        }
        String nn = System.getenv("KNOX_ZB_NODE_NAME");
        if (nn != null && !nn.isEmpty()) {
            nodeName = nn;
        }

        if (isFerricActive()) {
            stoodDownForFerric = true;
            active = false;
            log("ferric loader already active; ZombieBuddy bridge standing down");
            return;
        }

        parallelPackerOn = wallEnabled("PARALLEL_PACKER", "parallelPacker");
        fastZombieIngestOn = wallEnabled("FAST_ZOMBIE_INGEST", "fastZombieIngest");
        fastSaveOn = wallEnabled("FAST_SAVE", "fastSave");
        chunkCacheOn = wallEnabled("CHUNK_CACHE", "chunkCache");
        netZombieIndexOn = wallEnabled("NET_ZOMBIE_INDEX", "netZombieIndex");
        losIndexOn = wallEnabled("LOS_INDEX", "losIndex");
        nearVehicleOn = wallEnabled("NEAR_VEHICLE", "nearVehicle");
        soundRelevanceOn = wallEnabled("SOUND_RELEVANCE", "soundRelevance");

        bindFerricClasses();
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
                        + " sound_rel=" + COUNT_SOUND_REL.get());
            }
        }, "knox-zb-shutdown"));

        log("Knox Server " + VERSION + " (ZombieBuddy mod) initialized"
                + " [ParallelPacker=" + parallelPackerOn
                + " FastZombieIngest=" + fastZombieIngestOn
                + " FastSave=" + fastSaveOn
                + " ChunkCache=" + chunkCacheOn
                + " NetZombieIndex=" + netZombieIndexOn
                + " LosIndex=" + losIndexOn
                + " NearVehicle=" + nearVehicleOn
                + " SoundRelevance=" + soundRelevanceOn + "]");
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

    private static boolean wallEnabled(String envSuffix, String propSuffix) {
        String env = System.getenv("KNOX_ZB_" + envSuffix);
        if (env != null && !env.isEmpty()) {
            return !"0".equals(env) && !"false".equalsIgnoreCase(env);
        }
        String prop = System.getProperty("knox.zb." + propSuffix);
        if (prop != null && !prop.isEmpty()) {
            return !"0".equals(prop) && !"false".equalsIgnoreCase(prop);
        }
        return true;
    }

    private static void bindFerricClasses() {
        ClassLoader cl = KnoxZbBridge.class.getClassLoader();
        mParallelPacker = bindWall(cl, "knox.ferric.ParallelPacker", "postupdate", parallelPackerOn);
        mFastFlags = bindWall(cl, "knox.ferric.FastZombieIngest", "setBooleanVariables", fastZombieIngestOn);
        mFastWalk = bindWall(cl, "knox.ferric.FastZombieIngest", "setSpeedTypeFromWalkType", fastZombieIngestOn);
        mFastSave = bindWall(cl, "knox.ferric.FastSave", "saveAll", fastSaveOn);
        mChunkCacheSave = bindWall(cl, "knox.ferric.ChunkCache", "saveLoadedChunk", chunkCacheOn);
        mChunkCacheClear = bindWall(cl, "knox.ferric.ChunkCache", "clear", chunkCacheOn);
        mNetZombieGet = bindWall(cl, "knox.ferric.NetZombieIndex", "get", netZombieIndexOn);
        mLosIsCouldSee = bindWall(cl, "knox.ferric.LosIndex", "isCouldSee", losIndexOn);
        mNearVehicleCheck = bindWall(cl, "knox.ferric.NearVehicle", "check", nearVehicleOn);
        mSoundRelevant = bindWall(cl, "knox.ferric.SoundRelevance", "relevant", soundRelevanceOn);
    }

    private static Method bindWall(ClassLoader cl, String className, String methodName, boolean enabled) {
        try {
            Class<?> c = Class.forName(className, true, cl);
            armClass(c, enabled);
            for (Method m : c.getMethods()) {
                if (m.getName().equals(methodName)) {
                    return m;
                }
            }
        } catch (Throwable ignored) {
            // In stub-only test runs without full PZ classes, testDelegate handles dispatch.
        }
        return null;
    }

    private static void armClass(Class<?> c, boolean enabled) {
        try {
            Method setEn = c.getMethod("setEnabled", boolean.class);
            setEn.invoke(null, enabled);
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
        if (!chunkCacheOn || mChunkCacheClear == null) {
            return;
        }
        try {
            mChunkCacheClear.invoke(null);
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
        String json = String.format(
                "{\"node\":\"%s\",\"loader\":\"zombiebuddy\",\"version\":\"%s\",\"target_hz\":10,\"actual_tps\":10.0,"
                        + "\"tick_p50_ms\":%.3f,\"tick_p99_ms\":%.3f,\"tick_max_ms\":%.3f,"
                        + "\"player_count\":0,\"ticks\":%d,\"patches\":{"
                        + "\"parallel_packer_calls\":%d,\"fast_zombie_flags\":%d,\"fast_zombie_walk\":%d,"
                        + "\"fast_save_calls\":%d,\"chunk_cache_calls\":%d,\"net_zombie_calls\":%d,"
                        + "\"los_index_calls\":%d,\"near_vehicle_calls\":%d,\"sound_relevance_calls\":%d}}\n",
                nodeName, VERSION, p50, p99, max, COUNT_TICKS.get(),
                COUNT_PARALLEL_PACKER.get(), COUNT_FAST_FLAGS.get(), COUNT_FAST_WALK.get(),
                COUNT_FAST_SAVE.get(), COUNT_CHUNK_CACHE.get(), COUNT_NET_ZOMBIE.get(),
                COUNT_LOS_INDEX.get(), COUNT_NEAR_VEHICLE.get(), COUNT_SOUND_REL.get());
        try {
            Path parent = liveJsonPath.getParent();
            if (parent != null) {
                Files.createDirectories(parent);
            }
            Files.writeString(liveJsonPath, json, StandardCharsets.UTF_8);
        } catch (IOException ignored) {
        }
    }

    // --- Re-entry-Guarded Wall Dispatchers ---

    public static boolean enterParallelPacker(Object packer) {
        if (!active || !parallelPackerOn || IN_PARALLEL_PACKER.get() == Boolean.TRUE) {
            return false;
        }
        Delegate d = testDelegate;
        if (d != null) {
            IN_PARALLEL_PACKER.set(Boolean.TRUE);
            try {
                COUNT_PARALLEL_PACKER.incrementAndGet();
                d.onParallelPacker(packer);
                return true;
            } finally {
                IN_PARALLEL_PACKER.set(Boolean.FALSE);
            }
        }
        if (mParallelPacker == null) {
            return false;
        }
        IN_PARALLEL_PACKER.set(Boolean.TRUE);
        try {
            COUNT_PARALLEL_PACKER.incrementAndGet();
            mParallelPacker.invoke(null, packer);
            return true;
        } catch (Throwable ignored) {
            return false;
        } finally {
            IN_PARALLEL_PACKER.set(Boolean.FALSE);
        }
    }

    public static boolean enterFastZombieFlags(Object zombie, short rawFlags) {
        if (!active || !fastZombieIngestOn || IN_FAST_FLAGS.get() == Boolean.TRUE) {
            return false;
        }
        Delegate d = testDelegate;
        if (d != null) {
            IN_FAST_FLAGS.set(Boolean.TRUE);
            try {
                COUNT_FAST_FLAGS.incrementAndGet();
                d.onFastFlags(zombie, rawFlags);
                return true;
            } finally {
                IN_FAST_FLAGS.set(Boolean.FALSE);
            }
        }
        if (mFastFlags == null) {
            return false;
        }
        IN_FAST_FLAGS.set(Boolean.TRUE);
        try {
            COUNT_FAST_FLAGS.incrementAndGet();
            mFastFlags.invoke(null, zombie, rawFlags);
            return true;
        } catch (Throwable ignored) {
            return false;
        } finally {
            IN_FAST_FLAGS.set(Boolean.FALSE);
        }
    }

    public static boolean enterFastZombieWalk(Object zombie) {
        if (!active || !fastZombieIngestOn || IN_FAST_WALK.get() == Boolean.TRUE) {
            return false;
        }
        Delegate d = testDelegate;
        if (d != null) {
            IN_FAST_WALK.set(Boolean.TRUE);
            try {
                COUNT_FAST_WALK.incrementAndGet();
                d.onFastWalk(zombie);
                return true;
            } finally {
                IN_FAST_WALK.set(Boolean.FALSE);
            }
        }
        if (mFastWalk == null) {
            return false;
        }
        IN_FAST_WALK.set(Boolean.TRUE);
        try {
            COUNT_FAST_WALK.incrementAndGet();
            mFastWalk.invoke(null, zombie);
            return true;
        } catch (Throwable ignored) {
            return false;
        } finally {
            IN_FAST_WALK.set(Boolean.FALSE);
        }
    }

    public static boolean enterFastSave(Object serverMap) {
        if (!active || !fastSaveOn || IN_FAST_SAVE.get() == Boolean.TRUE) {
            return false;
        }
        Delegate d = testDelegate;
        if (d != null) {
            IN_FAST_SAVE.set(Boolean.TRUE);
            try {
                COUNT_FAST_SAVE.incrementAndGet();
                d.onFastSave(serverMap);
                return true;
            } finally {
                IN_FAST_SAVE.set(Boolean.FALSE);
            }
        }
        if (mFastSave == null) {
            return false;
        }
        IN_FAST_SAVE.set(Boolean.TRUE);
        try {
            COUNT_FAST_SAVE.incrementAndGet();
            mFastSave.invoke(null, serverMap);
            return true;
        } catch (Throwable ignored) {
            return false;
        } finally {
            IN_FAST_SAVE.set(Boolean.FALSE);
        }
    }

    public static boolean enterChunkCache(Object chunk, Object req, CRC32 crc) {
        if (!active || !chunkCacheOn || IN_CHUNK_CACHE.get() == Boolean.TRUE) {
            return false;
        }
        Delegate d = testDelegate;
        if (d != null) {
            IN_CHUNK_CACHE.set(Boolean.TRUE);
            try {
                COUNT_CHUNK_CACHE.incrementAndGet();
                d.onChunkCache(chunk, req, crc);
                return true;
            } finally {
                IN_CHUNK_CACHE.set(Boolean.FALSE);
            }
        }
        if (mChunkCacheSave == null) {
            return false;
        }
        IN_CHUNK_CACHE.set(Boolean.TRUE);
        try {
            COUNT_CHUNK_CACHE.incrementAndGet();
            mChunkCacheSave.invoke(null, chunk, req, crc);
            return true;
        } catch (Throwable ignored) {
            return false;
        } finally {
            IN_CHUNK_CACHE.set(Boolean.FALSE);
        }
    }

    public static Object enterNetZombie(Object list, Object conn, boolean[] handled) {
        if (!active || !netZombieIndexOn || IN_NET_ZOMBIE.get() == Boolean.TRUE) {
            handled[0] = false;
            return null;
        }
        Delegate d = testDelegate;
        if (d != null) {
            IN_NET_ZOMBIE.set(Boolean.TRUE);
            try {
                COUNT_NET_ZOMBIE.incrementAndGet();
                handled[0] = true;
                return d.onNetZombie(list, conn);
            } finally {
                IN_NET_ZOMBIE.set(Boolean.FALSE);
            }
        }
        if (mNetZombieGet == null) {
            handled[0] = false;
            return null;
        }
        IN_NET_ZOMBIE.set(Boolean.TRUE);
        try {
            COUNT_NET_ZOMBIE.incrementAndGet();
            handled[0] = true;
            return mNetZombieGet.invoke(null, list, conn);
        } catch (Throwable ignored) {
            handled[0] = false;
            return null;
        } finally {
            IN_NET_ZOMBIE.set(Boolean.FALSE);
        }
    }

    public static boolean enterLosIndex(Object los, Object player, Object sq, boolean[] outVal) {
        if (!active || !losIndexOn || IN_LOS_INDEX.get() == Boolean.TRUE) {
            return false;
        }
        Delegate d = testDelegate;
        if (d != null) {
            IN_LOS_INDEX.set(Boolean.TRUE);
            try {
                COUNT_LOS_INDEX.incrementAndGet();
                outVal[0] = d.onLosIndex(los, player, sq);
                return true;
            } finally {
                IN_LOS_INDEX.set(Boolean.FALSE);
            }
        }
        if (mLosIsCouldSee == null) {
            return false;
        }
        IN_LOS_INDEX.set(Boolean.TRUE);
        try {
            COUNT_LOS_INDEX.incrementAndGet();
            outVal[0] = (Boolean) mLosIsCouldSee.invoke(null, los, player, sq);
            return true;
        } catch (Throwable ignored) {
            return false;
        } finally {
            IN_LOS_INDEX.set(Boolean.FALSE);
        }
    }

    public static boolean enterNearVehicle(Object player, boolean[] outVal) {
        if (!active || !nearVehicleOn || IN_NEAR_VEHICLE.get() == Boolean.TRUE) {
            return false;
        }
        Delegate d = testDelegate;
        if (d != null) {
            IN_NEAR_VEHICLE.set(Boolean.TRUE);
            try {
                COUNT_NEAR_VEHICLE.incrementAndGet();
                outVal[0] = d.onNearVehicle(player);
                return true;
            } finally {
                IN_NEAR_VEHICLE.set(Boolean.FALSE);
            }
        }
        if (mNearVehicleCheck == null) {
            return false;
        }
        IN_NEAR_VEHICLE.set(Boolean.TRUE);
        try {
            COUNT_NEAR_VEHICLE.incrementAndGet();
            outVal[0] = (Boolean) mNearVehicleCheck.invoke(null, player);
            return true;
        } catch (Throwable ignored) {
            return false;
        } finally {
            IN_NEAR_VEHICLE.set(Boolean.FALSE);
        }
    }

    public static boolean enterSoundRelevance(Object mgr, Object conn, Set<?> out) {
        if (!active || !soundRelevanceOn || IN_SOUND_REL.get() == Boolean.TRUE) {
            return false;
        }
        Delegate d = testDelegate;
        if (d != null) {
            IN_SOUND_REL.set(Boolean.TRUE);
            try {
                COUNT_SOUND_REL.incrementAndGet();
                d.onSoundRelevance(mgr, conn, out);
                return true;
            } finally {
                IN_SOUND_REL.set(Boolean.FALSE);
            }
        }
        if (mSoundRelevant == null) {
            return false;
        }
        IN_SOUND_REL.set(Boolean.TRUE);
        try {
            COUNT_SOUND_REL.incrementAndGet();
            mSoundRelevant.invoke(null, mgr, conn, out);
            return true;
        } catch (Throwable ignored) {
            return false;
        } finally {
            IN_SOUND_REL.set(Boolean.FALSE);
        }
    }
}
