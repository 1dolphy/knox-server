package knox.ferric;

import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.invoke.VarHandle;
import java.util.ArrayList;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import zombie.debug.DebugLog;
import zombie.iso.IsoMetaGrid;
import zombie.network.GameServer;
import zombie.network.ServerChunkLoader;
import zombie.network.ServerMap;

/**
 * Wall 0o: Warm work-stealing parallel ServerMap.SaveAll() (KNOX_FERRIC_FAST_SAVE=1).
 *
 * Stock ServerMap.SaveAll() spawns 4 brand-new WorkerThreads from scratch on every save,
 * assigns cells statically (i % 4 — so dense Louisville cells bottleneck one thread while
 * others go idle), and polls quit flags in a Thread.sleep(10) loop on the main thread,
 * pushing multi-cell saves over SAVE_CLIENT_PAUSE_THRESHOLD_MS (600 ms) and freezing all
 * players mid-combat.
 *
 * FastSave keeps a warm daemon pool sized to min(availableProcessors, 16) (at least 4),
 * distributes cells dynamically via an AtomicInteger work-stealing cursor, awaits completion
 * on a zero-latency CountDownLatch, and invokes the exact same cell.Save(true),
 * cell.UpdateVehicle(), chunkLoader.updateSaved(), and grid.save() operations.
 */
public final class FastSave {
    public static final int OUT_LEN = 8;

    private static volatile boolean on = "1".equals(System.getenv("KNOX_FERRIC_FAST_SAVE"));

    public static void setEnabled(boolean enabled) {
        on = enabled;
    }
    private static final int THREADS = resolveThreads();

    private static final AtomicLong CALLS = new AtomicLong();
    private static final AtomicLong PARALLEL_SAVES = new AtomicLong();
    private static final AtomicLong CELLS_SAVED = new AtomicLong();
    private static final AtomicLong TOTAL_MS = new AtomicLong();
    private static final AtomicLong WORST_MS = new AtomicLong();
    private static final AtomicLong STOCK_FALLBACKS = new AtomicLong();

    private static final VarHandle VH_CHUNK_LOADER;
    private static final VarHandle VH_GRID;
    private static final MethodHandle MH_CHECK_PAUSE;
    private static final boolean HANDLES_OK;

    private static volatile ExecutorService pool;

    static {
        VarHandle cl = null;
        VarHandle gr = null;
        MethodHandle cp = null;
        boolean ok = false;
        try {
            MethodHandles.Lookup cellLk = MethodHandles.privateLookupIn(
                ServerMap.ServerCell.class, MethodHandles.lookup()
            );
            cl = cellLk.findStaticVarHandle(
                ServerMap.ServerCell.class, "chunkLoader", ServerChunkLoader.class
            );
            MethodHandles.Lookup mapLk = MethodHandles.privateLookupIn(
                ServerMap.class, MethodHandles.lookup()
            );
            gr = mapLk.findVarHandle(ServerMap.class, "grid", IsoMetaGrid.class);
            cp = mapLk.findSpecial(
                ServerMap.class,
                "checkClientPause",
                MethodType.methodType(void.class),
                ServerMap.class
            );
            ok = true;
        } catch (Throwable ignored) {
            ok = false;
        }
        VH_CHUNK_LOADER = cl;
        VH_GRID = gr;
        MH_CHECK_PAUSE = cp;
        HANDLES_OK = ok;
    }

    private FastSave() {}

    private static int resolveThreads() {
        String env = System.getenv("KNOX_FERRIC_FAST_SAVE_THREADS");
        if (env != null && !env.isEmpty()) {
            try {
                int v = Integer.parseInt(env.trim());
                if (v >= 2 && v <= 32) {
                    return v;
                }
            } catch (NumberFormatException ignored) {}
        }
        int cpus = Runtime.getRuntime().availableProcessors();
        return Math.max(4, Math.min(cpus, 16));
    }

    public static boolean handlesResolved() {
        return HANDLES_OK;
    }

    public static int threadCount() {
        return THREADS;
    }

    private static ExecutorService getPool() {
        ExecutorService p = pool;
        if (p != null) {
            return p;
        }
        synchronized (FastSave.class) {
            if (pool == null) {
                AtomicInteger tid = new AtomicInteger(1);
                pool = Executors.newFixedThreadPool(THREADS, r -> {
                    Thread t = new Thread(r, "knox-save-" + tid.getAndIncrement());
                    t.setDaemon(true);
                    return t;
                });
            }
            return pool;
        }
    }

    /**
     * Redirect target for ServerMap.SaveAll() inside ServerMap.QueuedSaveAll(boolean).
     */
    public static void saveAll(ServerMap map) {
        CALLS.incrementAndGet();
        if (!on || !HANDLES_OK || map == null) {
            STOCK_FALLBACKS.incrementAndGet();
            if (map != null) {
                map.SaveAll();
            }
            return;
        }
        long startNs = System.nanoTime();
        ArrayList<ServerMap.ServerCell> cells = map.loadedCells;
        int n = cells == null ? 0 : cells.size();
        ServerChunkLoader loader;
        IsoMetaGrid grid;
        try {
            loader = (ServerChunkLoader) VH_CHUNK_LOADER.get();
            grid = (IsoMetaGrid) VH_GRID.get(map);
        } catch (Throwable t) {
            STOCK_FALLBACKS.incrementAndGet();
            map.SaveAll();
            return;
        }

        if (GameServer.softReset || n < 4) {
            for (int i = 0; i < n; i++) {
                ServerMap.ServerCell cell = cells.get(i);
                cell.Save(false);
                cell.UpdateVehicle();
                invokeCheckPause(map);
            }
        } else {
            PARALLEL_SAVES.incrementAndGet();
            int workers = Math.min(THREADS, n);
            ExecutorService exec = getPool();
            AtomicInteger cursor = new AtomicInteger(0);
            CountDownLatch done = new CountDownLatch(workers);
            for (int w = 0; w < workers; w++) {
                exec.execute(() -> {
                    try {
                        for (;;) {
                            int idx = cursor.getAndIncrement();
                            if (idx >= n) {
                                break;
                            }
                            cells.get(idx).Save(true);
                        }
                    } finally {
                        done.countDown();
                    }
                });
            }
            // Main thread updates vehicles concurrently while workers serialize chunks.
            for (int i = 0; i < n; i++) {
                cells.get(i).UpdateVehicle();
            }
            // Zero-latency latch wait (checks client pause every 50 ms if still saving).
            for (;;) {
                try {
                    if (done.await(50L, TimeUnit.MILLISECONDS)) {
                        break;
                    }
                } catch (InterruptedException ignored) {}
                if (loader != null) {
                    loader.updateSaved();
                }
                invokeCheckPause(map);
            }
            if (loader != null) {
                loader.updateSaved();
            }
        }

        if (grid != null) {
            grid.save();
        }
        CELLS_SAVED.addAndGet(n);
        long elapsedMs = (System.nanoTime() - startNs) / 1_000_000L;
        TOTAL_MS.addAndGet(elapsedMs);
        WORST_MS.accumulateAndGet(elapsedMs, Math::max);
        DebugLog.log("SaveAll (knox-fast-save, " + THREADS + "t) took "
            + ((System.nanoTime() - startNs) / 1_000_000.0) + " ms");
    }

    private static void invokeCheckPause(ServerMap map) {
        try {
            MH_CHECK_PAUSE.invokeExact(map);
        } catch (Throwable ignored) {}
    }

    /**
     * Pure work-stealing scheduler helper tested directly by FastSaveCheck against
     * stock static i % 4 round-robin scheduling on skewed cell workloads.
     */
    public static int runWorkStealing(int count, int workers, java.util.function.IntConsumer task) {
        ExecutorService exec = getPool();
        int wCount = Math.max(1, Math.min(workers, count));
        AtomicInteger cursor = new AtomicInteger(0);
        AtomicInteger doneCount = new AtomicInteger(0);
        CountDownLatch latch = new CountDownLatch(wCount);
        for (int w = 0; w < wCount; w++) {
            exec.execute(() -> {
                try {
                    for (;;) {
                        int i = cursor.getAndIncrement();
                        if (i >= count) {
                            break;
                        }
                        task.accept(i);
                        doneCount.incrementAndGet();
                    }
                } finally {
                    latch.countDown();
                }
            });
        }
        try {
            latch.await();
        } catch (InterruptedException ignored) {
            Thread.currentThread().interrupt();
        }
        return doneCount.get();
    }

    public static void stats(int[] out) {
        if (out == null || out.length < OUT_LEN) {
            return;
        }
        out[0] = on ? 1 : 0;
        out[1] = HANDLES_OK ? 1 : 0;
        out[2] = THREADS;
        out[3] = (int) Math.min(Integer.MAX_VALUE, CALLS.get());
        out[4] = (int) Math.min(Integer.MAX_VALUE, PARALLEL_SAVES.get());
        out[5] = (int) Math.min(Integer.MAX_VALUE, CELLS_SAVED.get());
        out[6] = (int) Math.min(Integer.MAX_VALUE, WORST_MS.get());
        out[7] = (int) Math.min(Integer.MAX_VALUE, STOCK_FALLBACKS.get());
    }
}
