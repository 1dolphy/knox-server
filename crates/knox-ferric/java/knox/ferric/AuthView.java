package knox.ferric;

import java.util.List;

/**
 * The per-zombie connection view behind {@link AuthRedirect}, without game types, so
 * {@code java/check/AuthCheck.java} can test it on its own.
 *
 * <p>knox-ferric arms it once per tick, before the stock {@code NetworkZombiePacker.updateAuth()}
 * loop. Arming hands over a snapshot of the zombie list ({@link #items}) and, for each zombie
 * {@code j}, its candidate connections {@code cand[start[j] .. start[j + 1])}. Those are the
 * connection-list indices, in ascending order, that could hold a player close enough to own the
 * zombie. While one zombie is being decided ({@link #on}), the stock loop's {@code size()} and
 * {@code get(i)} on that connection list see only its candidates. They come in the list's own
 * order, so the stock code visits the same connections in the same order, minus ones it would
 * have skipped as out of range. Everything else gets the stock list: a zombie not in the snapshot,
 * another thread, a list whose size changed since arming, or the code after {@link #off}.
 *
 * <p>Probe mode (the first armed ticks): nothing is filtered. The redirected {@code size},
 * {@code get} and {@link #off} calls are counted on the armed list, which proves that every
 * redirect is in place before any of them changes what the stock code sees.
 */
public final class AuthView {
    private AuthView() {}

    static Object[] items;
    static int n;
    static int[] start;
    static int[] cand;
    static List<?> list;
    static int listSize;
    static Thread owner;
    static boolean probe;

    /** The next snapshot index to look at: the stock loop walks the list in order. */
    public static int cursor;
    /** One zombie is being decided: its candidates are {@code cand[lo .. hi)}. */
    public static boolean on;
    /** Probe mode: the zombie being decided is in the snapshot (counted, not filtered). */
    static boolean seen;
    public static int lo;
    public static int hi;

    /** Since arming: zombies filtered, zombies passed to the stock list, snapshot re-syncs. */
    public static int filtered;
    public static int passed;
    public static int resynced;
    /** Probe mode: redirected calls that reached this class on the armed list. */
    public static int sizeSeen;
    public static int getSeen;
    public static int offSeen;

    /** How far ahead of the cursor a zombie is looked for (zombies removed during the loop). */
    static final int RESYNC = 16;

    public static void arm(Object[] items, int n, int[] start, int[] cand, List<?> list, int listSize, Thread owner, boolean probe) {
        AuthView.items = items;
        AuthView.n = n;
        AuthView.start = start;
        AuthView.cand = cand;
        AuthView.list = list;
        AuthView.listSize = listSize;
        AuthView.owner = owner;
        AuthView.probe = probe;
        cursor = 0;
        on = false;
        seen = false;
        filtered = 0;
        passed = 0;
        resynced = 0;
        sizeSeen = 0;
        getSeen = 0;
        offSeen = 0;
    }

    public static void disarm() {
        items = null;
        start = null;
        cand = null;
        list = null;
        owner = null;
        on = false;
        seen = false;
    }

    /**
     * The stock decision for {@code item} is about to run. Returns its snapshot index and turns
     * the view on for it (in probe mode, only marks it seen), or -1: the stock list is used.
     */
    public static int enter(Object item) {
        Object[] it = items;
        on = false;
        seen = false;
        if (it == null || owner != Thread.currentThread() || list.size() != listSize) {
            passed++;
            return -1;
        }
        int end = Math.min(n, cursor + RESYNC);
        for (int j = cursor; j < end; j++) {
            if (it[j] == item) {
                if (j != cursor) {
                    resynced++;
                }
                cursor = j + 1;
                lo = start[j];
                hi = start[j + 1];
                if (probe) {
                    seen = true;
                } else {
                    on = true;
                }
                filtered++;
                return j;
            }
        }
        passed++;
        return -1;
    }

    public static void leave() {
        on = false;
        seen = false;
    }

    /** From here on in this decision the stock list is used (the code that needs every connection). */
    public static void off() {
        if (seen) {
            offSeen++;
        }
        on = false;
        seen = false;
    }

    public static int size(List<?> l) {
        if (l == list) {
            if (on) {
                return hi - lo;
            }
            if (seen) {
                sizeSeen++;
            }
        }
        return l.size();
    }

    public static Object get(List<?> l, int i) {
        if (l == list) {
            if (on) {
                if (i < 0 || i >= hi - lo) {
                    throw new IndexOutOfBoundsException("Index " + i + " out of bounds for length " + (hi - lo));
                }
                return l.get(cand[lo + i]);
            }
            if (seen) {
                getSeen++;
            }
        }
        return l.get(i);
    }
}
