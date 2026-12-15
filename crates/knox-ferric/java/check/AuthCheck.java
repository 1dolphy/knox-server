import java.util.ArrayList;
import java.util.List;
import java.util.Random;

import knox.ferric.AuthView;

/**
 * Checks knox.ferric.AuthView, the per-zombie connection view behind the ownership filter. Exit
 * 0 on success.
 *
 * <ul>
 *   <li>While a zombie is entered, size() and get(i) on the armed list show only its
 *       candidates, in order. Other lists, the code after off(), and zombies not in the
 *       snapshot get the stock list. So do another thread and a list whose size changed.
 *   <li>A zombie removed mid-loop shifts the stock loop; the view re-syncs.
 *   <li>Probe mode filters nothing and counts the redirected calls.
 *   <li>A decision written the way the stock loop is (walk size()/get(i), skip the owner, keep
 *       the nearest finite candidate with a 1.618 hysteresis, first found wins ties) gives the
 *       same owner through the view as through the full list. That holds on random worlds
 *       whenever the candidates hold every connection with a finite distance.
 *   <li>Control: candidates that drop one finite connection must change some decision, so a
 *       check that passed anything would fail here.
 * </ul>
 *
 *   javac -d <out> java/knox/ferric/AuthView.java && java -cp <out> java/check/AuthCheck.java
 */
public final class AuthCheck {
    static int failures = 0;

    static void expect(boolean ok, String what) {
        if (!ok) {
            failures++;
            System.out.println("FAIL " + what);
        }
    }

    static List<Object> walk(List<?> l) {
        List<Object> out = new ArrayList<>();
        int n = AuthView.size(l);
        for (int i = 0; i < n; i++) {
            out.add(AuthView.get(l, i));
        }
        return out;
    }

    /** The stock loop's shape: d[c] is Infinity when connection c has nobody close enough. */
    static int decide(List<Integer> conns, float[] d, int owner) {
        int best = owner;
        float bestD = owner >= 0 ? d[owner] : Float.POSITIVE_INFINITY;
        if (owner >= 0 && Float.isInfinite(bestD)) {
            best = -1;
        }
        int size = AuthView.size(conns);
        for (int i = 0; i < size; i++) {
            int c = (Integer) AuthView.get(conns, i);
            if (c == owner) {
                continue;
            }
            float x = d[c];
            if (Float.isInfinite(x)) {
                continue;
            }
            if (best < 0 || bestD > x * 1.618034f) {
                best = c;
                bestD = x;
            }
        }
        return best;
    }

    public static void main(String[] args) throws Exception {
        List<Integer> conns = new ArrayList<>();
        for (int i = 0; i < 6; i++) {
            conns.add(i);
        }
        List<Integer> other = new ArrayList<>(conns);
        Object[] zs = {"z0", "z1", "z2", "z3", "z4"};
        int[] start = {0, 2, 2, 5, 6, 6};
        int[] cand = {1, 4, 0, 2, 5, 3};
        Thread me = Thread.currentThread();

        AuthView.arm(zs, 5, start, cand, conns, 6, me, false);
        expect(AuthView.enter("z0") == 0, "z0 entered at 0");
        expect(walk(conns).equals(List.of(1, 4)), "z0 sees [1, 4]: " + walk(conns));
        expect(walk(other).equals(other), "another list is stock");
        AuthView.off();
        expect(walk(conns).equals(conns), "after off() the list is stock");
        AuthView.leave();
        expect(AuthView.enter("z1") == 1, "z1 entered at 1");
        expect(walk(conns).isEmpty(), "z1 sees nothing: " + walk(conns));
        boolean threw = false;
        try {
            AuthView.get(conns, 0);
        } catch (IndexOutOfBoundsException e) {
            threw = true;
        }
        expect(threw, "get past the candidates throws as the stock list would");
        AuthView.leave();
        expect(walk(conns).equals(conns), "after leave() the list is stock");
        // z2 removed during the loop: the stock loop's next element is z3.
        expect(AuthView.enter("z3") == 3 && AuthView.resynced == 1, "z3 found past a removal");
        expect(walk(conns).equals(List.of(3)), "z3 sees [3]: " + walk(conns));
        AuthView.leave();
        expect(AuthView.enter("zX") == -1 && walk(conns).equals(conns), "a zombie not in the snapshot is stock");
        expect(AuthView.enter("z4") == 4 && walk(conns).isEmpty(), "z4 still found after a miss");
        AuthView.leave();
        expect(AuthView.filtered == 4 && AuthView.passed == 1, "counts " + AuthView.filtered + "/" + AuthView.passed);
        AuthView.disarm();
        expect(AuthView.enter("z0") == -1 && walk(conns).equals(conns), "disarmed: stock");

        // Another thread, and a list whose size changed since arming.
        AuthView.arm(zs, 5, start, cand, conns, 6, new Thread(() -> {}), false);
        expect(AuthView.enter("z0") == -1 && walk(conns).equals(conns), "another thread: stock");
        AuthView.arm(zs, 5, start, cand, conns, 7, me, false);
        expect(AuthView.enter("z0") == -1 && walk(conns).equals(conns), "size changed: stock");

        // Probe mode: nothing filtered, the redirected calls counted.
        AuthView.arm(zs, 5, start, cand, conns, 6, me, true);
        expect(AuthView.enter("z0") == 0, "probe: z0 entered");
        expect(walk(conns).equals(conns), "probe: stock list");
        AuthView.off();
        AuthView.leave();
        expect(AuthView.sizeSeen == 1 && AuthView.getSeen == 6 && AuthView.offSeen == 1,
               "probe counts " + AuthView.sizeSeen + "/" + AuthView.getSeen + "/" + AuthView.offSeen);
        AuthView.disarm();

        // Random worlds: the stock-shaped decision through the view against the full list.
        Random r = new Random(42);
        int decisions = 0;
        int controlDiffs = 0;
        for (int world = 0; world < 300; world++) {
            int m = 1 + r.nextInt(40);
            List<Integer> cs = new ArrayList<>();
            for (int i = 0; i < m; i++) {
                cs.add(i);
            }
            int nz = 1 + r.nextInt(30);
            Object[] items = new Object[nz];
            float[][] d = new float[nz][m];
            int[] owner = new int[nz];
            int[] st = new int[nz + 1];
            int[] stDrop = new int[nz + 1];
            List<Integer> cd = new ArrayList<>();
            List<Integer> cdDrop = new ArrayList<>();
            for (int j = 0; j < nz; j++) {
                items[j] = "w" + world + "z" + j;
                owner[j] = r.nextInt(3) == 0 ? -1 : r.nextInt(m);
                st[j] = cd.size();
                stDrop[j] = cdDrop.size();
                boolean dropped = false;
                for (int c = 0; c < m; c++) {
                    boolean finite = r.nextInt(4) == 0;
                    d[j][c] = finite ? 1f + r.nextInt(60) : Float.POSITIVE_INFINITY;
                    // Candidates: every finite connection, plus some infinite ones (a superset).
                    if (finite || r.nextInt(5) == 0) {
                        cd.add(c);
                        // The control drops the first finite non-owner connection.
                        if (finite && !dropped && c != owner[j]) {
                            dropped = true;
                        } else {
                            cdDrop.add(c);
                        }
                    }
                }
            }
            st[nz] = cd.size();
            stDrop[nz] = cdDrop.size();
            int[] c1 = cd.stream().mapToInt(Integer::intValue).toArray();
            int[] c2 = cdDrop.stream().mapToInt(Integer::intValue).toArray();
            for (int pass = 0; pass < 2; pass++) {
                AuthView.arm(items, nz, pass == 0 ? st : stDrop, pass == 0 ? c1 : c2, cs, m, me, false);
                for (int j = 0; j < nz; j++) {
                    AuthView.disarm();
                    int want = decide(cs, d[j], owner[j]);
                    AuthView.arm(items, nz, pass == 0 ? st : stDrop, pass == 0 ? c1 : c2, cs, m, me, false);
                    AuthView.cursor = j;
                    expect(AuthView.enter(items[j]) == j, "random world " + world + " zombie " + j + " entered");
                    int got = decide(cs, d[j], owner[j]);
                    AuthView.leave();
                    if (pass == 0) {
                        decisions++;
                        expect(got == want, "world " + world + " zombie " + j + ": view chose " + got + ", full list " + want);
                    } else if (got != want) {
                        controlDiffs++;
                    }
                }
                AuthView.disarm();
            }
        }
        expect(controlDiffs > 0, "control: dropping a finite connection changed no decision");
        if (failures == 0) {
            System.out.println("AuthCheck: " + decisions + " decisions match through the view, control changed " + controlDiffs);
        } else {
            System.exit(1);
        }
    }
}
