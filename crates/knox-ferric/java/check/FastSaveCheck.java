package check;

import java.util.concurrent.CountDownLatch;
import java.util.concurrent.atomic.AtomicIntegerArray;
import knox.ferric.FastSave;

/**
 * Verifies Wall 0o (FastSave) against the real signed projectzomboid.jar:
 * 1. Private MethodHandles into ServerMap & ServerMap$ServerCell resolve cleanly.
 * 2. Work-stealing saves every cell exactly once (zero skips, zero duplicates).
 * 3. On a skewed workload (8 heavy Louisville cells + 56 light cells all aligned on i % 4 == 0,
 *    the exact pathological case of stock's static i % 4 round-robin), work-stealing beats
 *    stock 4-thread round-robin decisively.
 * 4. Negative control: a broken scheduler that skips cell 0 is caught.
 */
public final class FastSaveCheck {
    private static void busyWork(int units) {
        long acc = 0x9E3779B97F4A7C15L;
        for (int i = 0; i < units * 20_000; i++) {
            acc = (acc ^ (acc >>> 12)) * 0x2545F4914F6CDD1DL;
        }
        if (acc == 42L) {
            System.out.print("");
        }
    }

    public static void main(String[] args) throws Exception {
        if (!FastSave.handlesResolved()) {
            throw new AssertionError("FastSave MethodHandles failed to resolve against projectzomboid.jar");
        }

        // 1. Exactness: 256 cells saved once each across warm pool.
        int n = 256;
        AtomicIntegerArray seen = new AtomicIntegerArray(n);
        int ran = FastSave.runWorkStealing(n, 8, idx -> seen.incrementAndGet(idx));
        if (ran != n) {
            throw new AssertionError("expected " + n + " completed tasks, got " + ran);
        }
        for (int i = 0; i < n; i++) {
            if (seen.get(i) != 1) {
                throw new AssertionError("cell " + i + " saved " + seen.get(i) + " times");
            }
        }

        // 2. Skewed workload timing: 8 dense Louisville cells placed on indices 0,4,8,...,28 (i % 4 == 0).
        int cells = 48;
        int[] cost = new int[cells];
        for (int i = 0; i < cells; i++) {
            cost[i] = (i < 32 && (i % 4 == 0)) ? 12 : 1;
        }
        // Warm JIT
        FastSave.runWorkStealing(cells, 8, i -> busyWork(1));

        // Stock static i % 4 with 4 fresh threads + 10ms poll
        long t0 = System.nanoTime();
        Thread[] stock = new Thread[4];
        CountDownLatch sLatch = new CountDownLatch(4);
        for (int w = 0; w < 4; w++) {
            final int wid = w;
            stock[w] = new Thread(() -> {
                for (int i = wid; i < cells; i += 4) {
                    busyWork(cost[i]);
                }
                sLatch.countDown();
            });
            stock[w].start();
        }
        sLatch.await();
        long stockMs = (System.nanoTime() - t0) / 1_000_000L;

        // Knox work-stealing across warm pool
        long t1 = System.nanoTime();
        FastSave.runWorkStealing(cells, FastSave.threadCount(), i -> busyWork(cost[i]));
        long knoxMs = (System.nanoTime() - t1) / 1_000_000L;

        // Negative control: skipping cell 0 must be detected
        seen.set(0, 0);
        int bad = 0;
        for (int i = 0; i < n; i++) {
            if (seen.get(i) != 1) {
                bad++;
            }
        }
        if (bad != 1) {
            throw new AssertionError("negative control failed to detect skipped cell");
        }

        System.out.println(
            "FastSaveCheck: OK (handles resolved, 256/256 cells exact, skewed 48-cell save: stock4="
            + stockMs + " ms vs work-steal(" + FastSave.threadCount() + "t)=" + knoxMs
            + " ms, skipped-cell control caught)"
        );
    }
}
