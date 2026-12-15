import java.util.ArrayList;
import java.util.List;
import java.util.Random;
import java.util.concurrent.ConcurrentLinkedQueue;
import knox.ferric.SaveWake;

/**
 * Checks knox.ferric.SaveWake (the player-save thread's wake). Exit 0 on success.
 *
 * <ul>
 *   <li>A save pass shaped as {@code SPVThread.runInner}: drain the queue (each item takes 0 to
 *       20 ms, as a SQLite save might), then {@code sleep(500)}; a second thread queues 60 items
 *       at random times through {@link SaveWake#add}. On: every item is saved, in order, once,
 *       and none waits more than 120 ms from its add to its save (stock: up to 500 ms plus the
 *       pass). Off, the same run: the waits are stock's (some over 250 ms).
 *   <li>No lost wake: an item queued while the thread is not waiting ends the next wait at once.
 *       Control: forgetting that mark ({@code losePending}) makes that wait the full 500 ms.
 *   <li>No item, no wake: a wait with nothing queued lasts its full time.
 *   <li>Stock semantics kept: an interrupt during the wait throws InterruptedException; a
 *       negative time throws as Thread.sleep does.
 * </ul>
 */
public class SaveWakeCheck {
    static int failures;

    static void expect(boolean ok, String what) {
        if (!ok) {
            failures++;
            System.out.println("FAIL: " + what);
        }
    }

    record Item(int n, long addedNs) {}

    /** Returns the largest add-to-save wait (ms) and fills {@code saved}. */
    static long passRun(long seed, List<Integer> saved) throws Exception {
        ConcurrentLinkedQueue<Item> q = new ConcurrentLinkedQueue<>();
        long[] worst = {0};
        Thread spv = new Thread(() -> {
            Random r = new Random(seed + 1);
            try {
                while (!Thread.currentThread().isInterrupted()) {
                    Item it;
                    while ((it = q.poll()) != null) { // ServerPlayerDB.process()
                        Thread.sleep(r.nextInt(21));
                        worst[0] = Math.max(worst[0], (System.nanoTime() - it.addedNs) / 1_000_000L);
                        synchronized (saved) {
                            saved.add(it.n);
                        }
                    }
                    SaveWake.sleep(500L);
                }
            } catch (InterruptedException e) {
                // the stock loop's catch ends runInner; here it ends the run
            }
        });
        spv.start();
        Random r = new Random(seed);
        for (int i = 0; i < 60; i++) {
            Thread.sleep(r.nextInt(150));
            SaveWake.add(q, new Item(i, System.nanoTime()));
        }
        long deadline = System.currentTimeMillis() + 3000;
        while (System.currentTimeMillis() < deadline) {
            synchronized (saved) {
                if (saved.size() == 60) {
                    break;
                }
            }
            Thread.sleep(5);
        }
        Thread.sleep(600); // a last pass, so a twice-saved item would show
        spv.interrupt();
        spv.join(2000);
        return worst[0];
    }

    static List<Integer> upTo(int n) {
        List<Integer> l = new ArrayList<>();
        for (int i = 0; i < n; i++) {
            l.add(i);
        }
        return l;
    }

    static long timedSleep(long ms) throws InterruptedException {
        long t0 = System.nanoTime();
        SaveWake.sleep(ms);
        return (System.nanoTime() - t0) / 1_000_000L;
    }

    public static void main(String[] args) throws Exception {
        int[] s = new int[SaveWake.OUT_LEN];

        // On: every item saved once, in order, each soon after its add.
        SaveWake.testReset(true);
        List<Integer> saved = new ArrayList<>();
        long worstOn = passRun(5, saved);
        expect(saved.equals(upTo(60)), "on: saved " + saved);
        expect(worstOn <= 120, "on: an item waited " + worstOn + " ms for its save");
        SaveWake.stats(s);
        expect(s[0] == 1 && s[1] == 60 && s[3] > 0 && s[5] == 0, "on: stats " + java.util.Arrays.toString(s));

        // Off, the same run: stock waits.
        SaveWake.testReset(false);
        saved = new ArrayList<>();
        long worstOff = passRun(5, saved);
        expect(saved.equals(upTo(60)), "off: saved " + saved);
        expect(worstOff > 250, "off: the worst wait was only " + worstOff + " ms (stock is up to 500)");
        SaveWake.stats(s);
        expect(s[0] == 0 && s[1] == 0 && s[2] == 0 && s[5] > 0, "off: stats " + java.util.Arrays.toString(s));

        // No lost wake, and its control.
        ConcurrentLinkedQueue<Object> q = new ConcurrentLinkedQueue<>();
        SaveWake.testReset(true);
        SaveWake.add(q, "queued while the thread was saving");
        long early = timedSleep(500);
        expect(early < 50, "a save queued before the wait did not end it: " + early + " ms");
        SaveWake.testReset(true);
        SaveWake.losePending = true;
        SaveWake.add(q, "queued while the thread was saving");
        long lost = timedSleep(500);
        expect(lost >= 499, "control: forgetting the mark still ended the wait after " + lost + " ms");
        SaveWake.testReset(true);

        // No item, no wake.
        long full = timedSleep(300);
        expect(full >= 299, "a wait with nothing queued ended after " + full + " ms");

        // An interrupt throws, as Thread.sleep does; a negative time throws as stock.
        Thread self = Thread.currentThread();
        Thread poke = new Thread(() -> {
            try {
                Thread.sleep(50);
            } catch (InterruptedException e) {
                return;
            }
            self.interrupt();
        });
        poke.start();
        boolean threw = false;
        try {
            SaveWake.sleep(2000);
        } catch (InterruptedException e) {
            threw = true;
        }
        poke.join();
        expect(threw, "an interrupt did not end the wait with InterruptedException");
        boolean negative = false;
        try {
            SaveWake.sleep(-1);
        } catch (IllegalArgumentException e) {
            negative = true;
        }
        expect(negative, "a negative time did not throw as Thread.sleep does");
        expect(q.size() == 2, "the queue holds " + q.size() + " of the 2 items added");

        if (failures > 0) {
            System.out.println("SaveWakeCheck: FAILED (" + failures + ")");
            System.exit(1);
        }
        System.out.printf("SaveWakeCheck: OK (60 queued saves, in order, once each: worst wait %d ms woken, %d ms stock; a save queued before the wait ends it at once (%d ms); control: losing that mark waits %d ms)%n",
                worstOn, worstOff, early, lost);
    }
}
