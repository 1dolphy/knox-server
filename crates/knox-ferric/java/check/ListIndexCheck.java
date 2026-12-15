import java.util.ArrayList;
import java.util.Random;
import knox.ferric.ListIndex;

/**
 * Checks knox.ferric.ListIndex against ArrayList.contains on a churning list: appends, removals
 * by index and by object (which shift later elements down), inserts in the middle, and lookups of
 * members and non-members, 2 million operations. Every answer must equal the stock one, and most
 * must come from the remembered position. Control: trusting a remembered position without
 * looking must give wrong answers. Exit 0 on success.
 *
 *   javac -d <out> java/knox/ferric/ListIndex.java
 *   java -cp <out> java/check/ListIndexCheck.java
 */
public final class ListIndexCheck {
    /** churn: removals and inserts often, most lookups of removed objects (correctness stress).
     *  game: as in parseZombie, lookups of current members, about 1 removal per 500 lookups. */
    static long run(boolean trustStale, long seed, boolean game) {
        ListIndex.testSet(true, false, trustStale);
        Random r = new Random(seed);
        ArrayList<Object> list = new ArrayList<>();
        ArrayList<Object> all = new ArrayList<>();
        for (int i = 0; i < 4400; i++) {
            Object o = new Object();
            list.add(o);
            all.add(o);
        }
        long differ = 0;
        for (int k = 0; k < 2_000_000; k++) {
            int op = r.nextInt(game ? 50_000 : 1000);
            if (op < 6 && !list.isEmpty()) {
                list.remove(r.nextInt(list.size()));
            } else if (op < 9 && !list.isEmpty()) {
                list.remove(all.get(r.nextInt(all.size())));
            } else if (op < 15) {
                Object o = new Object();
                all.add(o);
                list.add(o);
            } else if (op < 16) {
                Object o = new Object();
                all.add(o);
                list.add(r.nextInt(list.size() + 1), o);
            } else {
                Object o = game && !list.isEmpty() && r.nextInt(20) != 0 ? list.get(r.nextInt(list.size())) : all.get(r.nextInt(all.size()));
                if (ListIndex.contains(list, o) != list.contains(o)) {
                    differ++;
                }
            }
        }
        return differ;
    }

    public static void main(String[] args) {
        long d1 = run(false, 1, false);
        int[] a = new int[ListIndex.OUT_LEN];
        ListIndex.stats(a);
        long d2 = run(false, 2, true);
        int[] s = new int[ListIndex.OUT_LEN];
        ListIndex.stats(s);
        long calls = s[2] - a[2], hits = s[4] - a[4];
        long control = run(true, 1, false);
        boolean ok = d1 == 0 && d2 == 0 && hits > calls / 2 && control > 0;
        System.out.println((ok ? "ListIndexCheck: OK" : "ListIndexCheck: FAIL") + " (churn and game-shaped, 2M operations each: " + (d1 + d2)
                + " answers differed; game-shaped: " + hits + " of " + calls + " lookups at the remembered position, " + (s[5] - a[5])
                + " after moving (" + (s[6] - a[6]) + " steps), " + (s[7] - a[7]) + " from the start, " + (s[8] - a[8])
                + " not in the list; control (stale positions trusted): " + control + " differed)");
        if (!ok) {
            System.exit(1);
        }
    }
}
