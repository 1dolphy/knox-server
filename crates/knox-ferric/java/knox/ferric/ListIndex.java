package knox.ferric;

import java.util.ArrayList;
import java.util.IdentityHashMap;

/**
 * An exact, mostly constant-time {@code ArrayList.contains} for the cell's zombie list (wall 0i,
 * {@code KNOX_FERRIC_ZOMBIE_LIST_INDEX=1}).
 *
 * <p>42.22.2's {@code NetworkZombiePacker.parseZombie} handles every zombie update a client sends
 * for a zombie it owns, and checks {@code IsoCell.getZombieList().contains(zombie)} each time: a
 * scan of every zombie in the loaded world (4,400 in the 500-player run). That one call was 3.2% of
 * the main thread there (JFR, part 4 series 11). ferric redirects it here.
 *
 * <p>The answer is always read off the list itself. A remembered position is used only if the list
 * holds this very object there now. Otherwise it is searched for: below the remembered position
 * first (removing an earlier element moves it down), then above. An object with no remembered
 * position is searched from the start, as {@code indexOf} does. "Not in the list" is only answered
 * after every element was compared. {@code contains} compares with {@code equals}; this class is
 * used only for objects whose class keeps {@code Object.equals} (identity), and for one thread
 * (the first caller); anything else goes to the stock call.
 */
public final class ListIndex {
    /** {@link #stats} length. */
    public static final int OUT_LEN = 12;
    /** Remembered positions beyond twice the list's size before they are all forgotten. */
    static final int SLACK = 4096;

    static volatile boolean on = "1".equals(System.getenv("KNOX_FERRIC_ZOMBIE_LIST_INDEX"));
    static volatile boolean verify = "1".equals(System.getenv("KNOX_FERRIC_ZOMBIE_LIST_VERIFY"));
    /** The check's negative control: trust a remembered position without looking. */
    static boolean trustStale = false;

    private static Thread owner;
    private static ArrayList<?> list;
    private static final IdentityHashMap<Object, Integer> POS = new IdentityHashMap<>();
    private static final IdentityHashMap<Class<?>, Boolean> IDENTITY = new IdentityHashMap<>();
    static long calls, stock, hits, moved, movedSteps, found, absent, clears, verifyChecked, verifyDiffered, otherThread, ownEquals;

    private ListIndex() {}

    private static boolean identityEquals(Class<?> c) {
        Boolean b = IDENTITY.get(c);
        if (b == null) {
            try {
                b = c.getMethod("equals", Object.class).getDeclaringClass() == Object.class;
            } catch (NoSuchMethodException e) {
                b = false;
            }
            IDENTITY.put(c, b);
        }
        return b;
    }

    /** Replaces {@code list.contains(o)} in {@code NetworkZombiePacker.parseZombie}. */
    public static boolean contains(ArrayList<?> l, Object o) {
        Thread t = Thread.currentThread();
        synchronized (ListIndex.class) {
            if (owner == null) {
                owner = t;
            }
        }
        if (t != owner) {
            otherThread++;
            return l.contains(o);
        }
        calls++;
        if (!on || o == null) {
            stock++;
            return l.contains(o);
        }
        if (!identityEquals(o.getClass())) {
            ownEquals++;
            return l.contains(o);
        }
        boolean r = indexed(l, o);
        if (verify) {
            verifyChecked++;
            if (r != l.contains(o)) {
                verifyDiffered++;
            }
        }
        return r;
    }

    private static boolean indexed(ArrayList<?> l, Object o) {
        if (l != list) {
            list = l;
            POS.clear();
        }
        int n = l.size();
        Integer p = POS.get(o);
        if (p != null) {
            int i = p;
            if (trustStale || (i < n && l.get(i) == o)) {
                hits++;
                return true;
            }
            int start = Math.min(i, n - 1);
            for (int j = start; j >= 0; j--) {
                if (l.get(j) == o) {
                    POS.put(o, j);
                    moved++;
                    movedSteps += start - j;
                    return true;
                }
            }
            for (int j = i + 1; j < n; j++) {
                if (l.get(j) == o) {
                    POS.put(o, j);
                    moved++;
                    movedSteps += j - i;
                    return true;
                }
            }
            POS.remove(o);
            absent++;
            return false;
        }
        for (int j = 0; j < n; j++) {
            if (l.get(j) == o) {
                if (POS.size() > 2 * n + SLACK) {
                    POS.clear();
                    clears++;
                }
                POS.put(o, j);
                found++;
                return true;
            }
        }
        absent++;
        return false;
    }

    /**
     * on, verify, calls, stock-path calls, answered at the remembered position, found after
     * moving (and the steps it took), found from the start, not in the list, forgets, verify
     * checks and differences. Saturated at {@code Integer.MAX_VALUE}.
     */
    public static synchronized void stats(int[] out) {
        long[] v = {on ? 1 : 0, verify ? 1 : 0, calls, stock + ownEquals + otherThread, hits, moved, movedSteps, found, absent, clears,
            verifyChecked, verifyDiffered};
        for (int i = 0; i < OUT_LEN && i < out.length; i++) {
            out[i] = (int) Math.min(Integer.MAX_VALUE, v[i]);
        }
    }

    /** For the check (java/check/ListIndexCheck.java). */
    public static void testSet(boolean onV, boolean verifyV, boolean trustStaleV) {
        on = onV;
        verify = verifyV;
        trustStale = trustStaleV;
    }
}
