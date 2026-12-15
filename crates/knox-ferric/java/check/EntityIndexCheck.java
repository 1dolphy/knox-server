import java.util.ArrayList;
import java.util.List;
import java.util.Random;

import knox.ferric.EntityIndex;
import zombie.entity.util.Array;

/**
 * Checks knox.ferric.EntityIndex against the stock zombie.entity.util.Array it serves. Needs the
 * game jar on the class path. Exit 0 on success.
 *
 * <ul>
 *   <li>Random add / remove sequences on unordered arrays (one engine-style, three bucket-style),
 *       run once through the stock Array calls and once through EntityIndex's four call-site
 *       targets: every call returns the same value and leaves the same elements in the same order.
 *       Contents added before the index was armed, removals of absent entities, equality removals,
 *       calls from another thread, a second copy of an entity and verify mode are all covered.
 *   <li>Before it is armed, or before every site was seen, nothing is indexed.
 *   <li>Control (mode CONTROL): stale positions appear and are caught (same results, stale > 0).
 *       With the checks off, the same control must give different arrays: the comparison above
 *       would catch a wrong position.
 *   <li>Timing (printed only): removing a quarter of 50 000 entities, stock against indexed.
 * </ul>
 *
 *   javac -cp <game jar> -d <out> java/knox/ferric/EntityIndex.java
 *   java -cp <out>:<game jar> java/check/EntityIndexCheck.java
 */
public final class EntityIndexCheck {
    static int failures = 0;

    static void expect(boolean ok, String what) {
        if (!ok) {
            failures++;
            System.out.println("FAIL " + what);
        }
    }

    static final class Ent {
        final int id;

        Ent(int id) {
            this.id = id;
        }

        @Override
        public String toString() {
            return "e" + id;
        }
    }

    static int[] stats() {
        int[] s = new int[EntityIndex.OUT_LEN];
        EntityIndex.stats(s);
        return s;
    }

    static boolean same(Array<?> a, Array<?> b) {
        if (a.size != b.size) {
            return false;
        }
        for (int i = 0; i < a.size; i++) {
            if (a.items[i] != b.items[i]) {
                return false;
            }
        }
        return true;
    }

    /** Touches all four sites once on a scratch array, so the index can go live. */
    static void touchSites() {
        Array<Object> t = new Array<>(false, 4);
        Object o = new Object();
        EntityIndex.addEngine(t, o);
        EntityIndex.removeEngine(t, o, true);
        EntityIndex.addBucket(t, o);
        EntityIndex.removeBucket(t, o, true);
    }

    /**
     * One random run. Returns the number of calls whose result or array differed from stock (an
     * exception counts as a difference).
     */
    static int run(long seed, int ops, int prefill, boolean armed, int mode, boolean withOdd) throws Exception {
        Random r = new Random(seed);
        int k = 4;
        List<Array<Object>> stock = new ArrayList<>();
        List<Array<Object>> ours = new ArrayList<>();
        List<List<Ent>> present = new ArrayList<>();
        int next = 0;
        for (int j = 0; j < k; j++) {
            stock.add(new Array<>(false, 16));
            ours.add(new Array<>(false, 16));
            present.add(new ArrayList<>());
        }
        // Contents that were there before the index was armed.
        for (int j = 0; j < k; j++) {
            for (int i = 0; i < prefill; i++) {
                Ent e = new Ent(next++);
                stock.get(j).add(e);
                ours.get(j).add(e);
                present.get(j).add(e);
            }
        }
        if (armed) {
            EntityIndex.arm(mode);
            touchSites();
        }
        List<Ent> gone = new ArrayList<>();
        int differed = 0;
        for (int op = 0; op < ops; op++) {
            int j = r.nextInt(k);
            boolean engine = j == 0;
            Array<Object> s = stock.get(j);
            Array<Object> o = ours.get(j);
            List<Ent> p = present.get(j);
            int pick = r.nextInt(100);
            try {
                if (pick < 45 || p.isEmpty()) {
                    Ent e = new Ent(next++);
                    s.add(e);
                    if (engine) {
                        EntityIndex.addEngine(o, e);
                    } else {
                        EntityIndex.addBucket(o, e);
                    }
                    p.add(e);
                } else if (pick < 93 || !withOdd) {
                    Ent e = p.remove(r.nextInt(p.size()));
                    boolean a = s.removeValue(e, true);
                    boolean b = engine ? EntityIndex.removeEngine(o, e, true) : EntityIndex.removeBucket(o, e, true);
                    if (a != b) {
                        differed++;
                    }
                    gone.add(e);
                } else if (pick < 95) {
                    // An entity this array does not hold.
                    Ent e = gone.isEmpty() || r.nextBoolean() ? new Ent(next++) : gone.get(r.nextInt(gone.size()));
                    boolean a = s.removeValue(e, true);
                    boolean b = engine ? EntityIndex.removeEngine(o, e, true) : EntityIndex.removeBucket(o, e, true);
                    if (a != b) {
                        differed++;
                    }
                } else if (pick < 97) {
                    // An equality removal (Ent keeps Object.equals, so the same element).
                    Ent e = p.remove(r.nextInt(p.size()));
                    boolean a = s.removeValue(e, false);
                    boolean b = EntityIndex.removeBucket(o, e, false);
                    if (a != b) {
                        differed++;
                    }
                } else if (pick < 99) {
                    // The same calls from another thread.
                    Ent e = p.remove(r.nextInt(p.size()));
                    Ent f = new Ent(next++);
                    boolean[] b = new boolean[1];
                    Thread t = new Thread(() -> {
                        b[0] = EntityIndex.removeBucket(o, e, true);
                        EntityIndex.addBucket(o, f);
                    });
                    t.start();
                    t.join();
                    boolean a = s.removeValue(e, true);
                    s.add(f);
                    p.add(f);
                    if (a != b[0]) {
                        differed++;
                    }
                } else {
                    // A second copy of a held entity (the game never does this): stock removes the
                    // first copy.
                    Ent e = p.get(r.nextInt(p.size()));
                    s.add(e);
                    EntityIndex.addBucket(o, e);
                    p.add(e);
                }
            } catch (RuntimeException ex) {
                differed++;
            }
            if (!same(s, o)) {
                differed++;
                // Start that array over from the stock contents, so one difference is counted once.
                o.clear();
                o.addAll(s);
                EntityIndex.arm(mode);
            }
        }
        return differed;
    }

    public static void main(String[] args) throws Exception {
        // Not armed: stock calls only.
        EntityIndex.testReset();
        expect(run(1, 20_000, 50, false, 0, true) == 0, "not armed: differs from stock");
        int[] s = stats();
        expect(s[5] == 0 && s[4] == 0, "not armed but indexed " + s[5]);

        // Armed but a site never seen: still stock.
        EntityIndex.testReset();
        EntityIndex.arm(EntityIndex.ON);
        Array<Object> a = new Array<>(false, 4);
        Object x = new Object();
        EntityIndex.addEngine(a, x);
        EntityIndex.addBucket(a, new Object());
        EntityIndex.removeEngine(a, x, true);
        s = stats();
        expect(s[4] == 0 && s[5] == 0, "live before the bucket removal site was seen");

        // On, plain sequences (what the game does): identical, every removal indexed, no checks hit.
        EntityIndex.testReset();
        int d = 0;
        for (long seed = 2; seed < 12; seed++) {
            d += run(seed, 40_000, seed < 7 ? 0 : 300, true, EntityIndex.ON, false);
        }
        s = stats();
        expect(d == 0, "on: " + d + " calls differed from stock");
        expect(s[4] == 1, "on: not live");
        expect(s[5] > 100_000, "on: only " + s[5] + " removals indexed");
        expect(s[6] == 0 && s[7] == 0 && s[8] == 0 && s[9] == 0, "on: stock path / missing / stale / duplicates "
            + s[6] + "/" + s[7] + "/" + s[8] + "/" + s[9]);
        int plainIndexed = s[5];

        // On, with every odd case: identical, and each odd case took its safe path.
        EntityIndex.testReset();
        d = 0;
        for (long seed = 20; seed < 26; seed++) {
            d += run(seed, 40_000, 200, true, EntityIndex.ON | EntityIndex.VERIFY, true);
        }
        s = stats();
        expect(d == 0, "odd cases: " + d + " calls differed from stock");
        expect(s[6] > 0 && s[7] > 0 && s[9] > 0 && s[12] > 0, "odd cases not exercised: stock path "
            + s[6] + " missing " + s[7] + " duplicates " + s[9] + " other thread " + s[12]);
        expect(s[13] > 10_000 && s[14] == 0, "verify: checked " + s[13] + " differed " + s[14]);
        expect(s[8] == 0, "odd cases: stale positions " + s[8]);

        // Control: positions go stale and are caught.
        EntityIndex.testReset();
        d = 0;
        for (long seed = 40; seed < 44; seed++) {
            d += run(seed, 40_000, 100, true, EntityIndex.ON | EntityIndex.CONTROL | EntityIndex.VERIFY, false);
        }
        s = stats();
        expect(d == 0, "control with the checks: " + d + " calls differed");
        expect(s[8] > 1000, "control: only " + s[8] + " stale positions");
        expect(s[14] > 1000, "control: verify saw only " + s[14] + " differing positions");

        // Control without the checks: the comparison must see it.
        EntityIndex.testReset();
        EntityIndex.testCheckPositions(false);
        d = 0;
        for (long seed = 40; seed < 44; seed++) {
            d += run(seed, 40_000, 100, true, EntityIndex.ON | EntityIndex.CONTROL, false);
        }
        EntityIndex.testCheckPositions(true);
        expect(d > 100, "control without the checks: only " + d + " differences seen");
        int controlDiffs = d;

        // TIMED without ON: the redirects in place, every call the stock one, every removal timed.
        EntityIndex.testReset();
        d = run(60, 20_000, 100, true, EntityIndex.TIMED, false);
        EntityIndex.tick(true);
        s = stats();
        expect(d == 0, "timed, off: " + d + " calls differed from stock");
        expect(s[4] == 0 && s[5] == 0, "timed without ON went live: indexed " + s[5]);
        expect(s[17] == 1 && s[18] > 1000, "timed, off: measured ticks " + s[17] + ", removals " + s[18]);
        expect(s[19] >= s[20] && s[20] >= s[21], "timed, off: total " + s[19] + " < slowest tick " + s[20]
            + " or < slowest call " + s[21]);
        int timedOffCalls = s[18];

        // TIMED with ON: indexed and timed.
        EntityIndex.testReset();
        d = run(61, 20_000, 100, true, EntityIndex.ON | EntityIndex.TIMED, false);
        EntityIndex.tick(true);
        s = stats();
        expect(d == 0, "timed, on: " + d + " calls differed from stock");
        expect(s[4] == 1 && s[5] > 1000 && s[18] > 1000, "timed, on: live " + s[4] + " indexed " + s[5]
            + " timed " + s[18]);

        // Control: a tick closed as not measured adds nothing to the totals; the next measured tick
        // starts from zero.
        EntityIndex.testReset();
        run(62, 5_000, 50, true, EntityIndex.ON | EntityIndex.TIMED, false);
        EntityIndex.tick(false);
        s = stats();
        expect(s[17] == 0 && s[18] == 0 && s[19] == 0, "an unmeasured tick was counted: " + s[17] + "/" + s[18]);
        EntityIndex.tick(true);
        s = stats();
        expect(s[17] == 1 && s[18] == 0, "an empty measured tick: ticks " + s[17] + ", removals " + s[18]);
        // Another thread's tick call is ignored (only the main loop closes ticks).
        Thread th = new Thread(() -> EntityIndex.tick(true));
        th.start();
        th.join();
        s = stats();
        expect(s[17] == 1, "a tick call from another thread was counted");

        // Timed at the game's scale: a quarter of 50 000 removed, stock scan against the index,
        // both through the TIMED path (printed only).
        long[] timedUs = new long[2];
        for (int pass = 0; pass < 2; pass++) {
            EntityIndex.testReset();
            int m = 50_000;
            Ent[] te = new Ent[m];
            Array<Object> arr = new Array<>(false, m);
            for (int i = 0; i < m; i++) {
                te[i] = new Ent(i);
                arr.add(te[i]);
            }
            EntityIndex.arm(pass == 0 ? EntityIndex.TIMED : EntityIndex.ON | EntityIndex.TIMED);
            touchSites();
            EntityIndex.tick(false);
            // Distinct entities in random order (an absent one would cost the index a rebuild).
            Random tr = new Random(8);
            int[] pm = new int[m];
            for (int i = 0; i < m; i++) {
                pm[i] = i;
            }
            for (int i = m - 1; i > 0; i--) {
                int j = tr.nextInt(i + 1);
                int t = pm[i];
                pm[i] = pm[j];
                pm[j] = t;
            }
            for (int i = 0; i < m / 4; i++) {
                EntityIndex.removeEngine(arr, te[pm[i]], true);
            }
            EntityIndex.tick(true);
            s = stats();
            timedUs[pass] = s[19];
        }

        // Timing: remove a quarter of 50 000 entities, in random order.
        EntityIndex.testReset();
        int n = 50_000;
        Ent[] es = new Ent[n];
        Array<Object> st = new Array<>(false, n);
        Array<Object> ix = new Array<>(false, n);
        for (int i = 0; i < n; i++) {
            es[i] = new Ent(i);
            st.add(es[i]);
            ix.add(es[i]);
        }
        EntityIndex.arm(EntityIndex.ON);
        touchSites();
        Random r = new Random(7);
        int[] perm = new int[n];
        for (int i = 0; i < n; i++) {
            perm[i] = i;
        }
        for (int i = n - 1; i > 0; i--) {
            int j = r.nextInt(i + 1);
            int t = perm[i];
            perm[i] = perm[j];
            perm[j] = t;
        }
        int[] order = java.util.Arrays.copyOf(perm, n / 4);
        long t0 = System.nanoTime();
        for (int i : order) {
            st.removeValue(es[i], true);
        }
        long t1 = System.nanoTime();
        for (int i : order) {
            EntityIndex.removeEngine(ix, es[i], true);
        }
        long t2 = System.nanoTime();
        expect(same(st, ix), "timing run: arrays differ");
        EntityIndex.testReset();

        if (failures > 0) {
            System.out.println("EntityIndexCheck: " + failures + " failures");
            System.exit(1);
        }
        System.out.printf("EntityIndexCheck: ok (%d removals indexed with 0 differences; control: stale caught, "
                + "%d differences without the checks; %d of 50000 removed: stock %.1f ms, indexed %.1f ms; "
                + "timed mode: %d stock removals timed, 12500 removals of 50000 timed in-path: stock %.1f ms, indexed %.1f ms)%n",
            plainIndexed, controlDiffs, order.length, (t1 - t0) / 1e6, (t2 - t1) / 1e6,
            timedOffCalls, timedUs[0] / 1e3, timedUs[1] / 1e3);
    }
}
