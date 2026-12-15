package knox.ferric;

import java.util.IdentityHashMap;

import zombie.entity.util.Array;

/**
 * knox-ferric's entity index (`KNOX_FERRIC_ENTITY_INDEX=1`, `entity_hook.rs`), for Project Zomboid
 * 42.22.2: constant-time entity removal for the ECS engine and its buckets.
 *
 * <p>Stock removes an entity from {@code EngineEntityManager.entities} and from every
 * {@code EntityBucket.entities} that holds it with {@code Array.removeValue(entity, true)}: a
 * linear identity scan over every entity in the loaded world, then {@code removeIndex}. A chunk
 * unload removes thousands of entities at once, so those scans fill the slowest ticks (JFR at 64
 * players: 19 to 47% of the samples in each of the three slowest ticks).
 *
 * <p>Both arrays are unordered ({@code removeIndex} moves the last element into the gap) and hold
 * each entity at most once: the engine throws on a second add, and a bucket adds only while the
 * entity's bucket bit is clear and removes only while it is set. So the stock scan finds the
 * entity's only position. This class keeps that position in an identity map and calls the same
 * {@code removeIndex}, so the array after every call is the stock array, element for element and
 * in the same order. ferric's {@code redirect_call} sends the four call sites that are the only
 * writers of those arrays here (the fields are private, and the {@code ImmutableArray} views are
 * read-only):
 *
 * <ul>
 *   <li>{@code Array.add} in {@code EngineEntityManager.addEntityInternal} to {@link #addEngine};
 *   <li>{@code Array.removeValue} in {@code EngineEntityManager.removeEntityInternal} to
 *       {@link #removeEngine};
 *   <li>{@code Array.add} and {@code Array.removeValue} in {@code EntityBucket.updateMembership}
 *       to {@link #addBucket} and {@link #removeBucket}.
 * </ul>
 *
 * <p>Until {@link #arm} is called and each of the four sites has been seen once (proof that every
 * redirect is in place), every call is the stock call. After that, an array's index is built from
 * its contents the first time it is needed. A position is used only after checking that the array
 * holds the entity there; anything unexpected (a stale or missing position, a second copy, a call
 * from another thread, an ordered array, an equality removal) takes the stock path, and the index
 * of that array is rebuilt before it is used again.
 *
 * <p>Modes (bits, {@link #arm}): {@link #ON}; {@link #VERIFY} also runs the stock scan before every
 * indexed removal and counts positions that differ; {@link #CONTROL}, the negative control, leaves
 * out the update of the element {@code removeIndex} moves, so later positions go stale and the
 * checks must catch them. {@link #TIMED} times every removal on the main thread; once a tick,
 * {@link #tick} closes that tick's total. Without {@link #ON}, the redirects stay in place but
 * every call takes the stock scan, so an off run carries the same instrumentation as an on run.
 */
public final class EntityIndex {
    private EntityIndex() {}

    public static final int ON = 1;
    public static final int VERIFY = 2;
    public static final int CONTROL = 4;
    public static final int TIMED = 8;
    /** More arrays than this means arrays are being replaced: the index is dropped and rebuilt. */
    static final int MAX_ARRAYS = 4096;

    /** Off only in the test of the checks themselves: positions are then trusted unchecked. */
    private static boolean checkPositions = true;

    private static final Object LOCK = new Object();

    private static final class Idx {
        final IdentityHashMap<Object, Integer> pos = new IdentityHashMap<>();
        boolean valid;
    }

    private static final IdentityHashMap<Array<?>, Idx> INDEX = new IdentityHashMap<>();
    private static Array<?> lastArray;
    private static Idx lastIdx;
    private static volatile int mode;
    private static volatile Thread owner;

    // Calls seen per site (from the start, armed or not).
    private static long addE, removeE, addB, removeB;
    // Live path.
    private static long indexed, stockPath, missing, stale, duplicates, rebuilds, rebuiltElements;
    private static long otherThread, verifyChecked, verifyDiffered, dropped;
    private static int maxSize;
    // TIMED: the current tick's removals (main thread only), and the measured ticks' totals.
    private static long tickNanos, tickCalls, tickMaxCall;
    private static long winTicks, winCalls, winNanos, winMaxTick, winMaxCall;

    /** Length of the array {@link #stats} fills. */
    public static final int OUT_LEN = 22;

    /** Starts the index on the calling thread, which is then the only one served from it. */
    public static void arm(int m) {
        synchronized (LOCK) {
            owner = Thread.currentThread();
            INDEX.clear();
            lastArray = null;
            lastIdx = null;
            mode = m;
        }
    }

    /** For EntityIndexCheck: false trusts every position unchecked (the test of the checks). */
    public static void testCheckPositions(boolean on) {
        checkPositions = on;
    }

    /** For EntityIndexCheck: back to the stock path for every call, all counters zero. */
    public static void testReset() {
        disarm();
        resetCounters();
    }

    private static void disarm() {
        synchronized (LOCK) {
            mode = 0;
            owner = null;
            INDEX.clear();
            lastArray = null;
            lastIdx = null;
        }
    }

    public static void addEngine(Array<Object> a, Object e) {
        addE++;
        add(a, e);
    }

    public static boolean removeEngine(Array<Object> a, Object e, boolean identity) {
        removeE++;
        return (mode & TIMED) == 0 ? remove(a, e, identity) : timed(a, e, identity);
    }

    public static void addBucket(Array<Object> a, Object e) {
        addB++;
        add(a, e);
    }

    public static boolean removeBucket(Array<Object> a, Object e, boolean identity) {
        removeB++;
        return (mode & TIMED) == 0 ? remove(a, e, identity) : timed(a, e, identity);
    }

    /** {@link #remove}, timed; only the main thread's removals count toward its ticks. */
    private static boolean timed(Array<Object> a, Object e, boolean identity) {
        long t0 = System.nanoTime();
        boolean r = remove(a, e, identity);
        long dt = System.nanoTime() - t0;
        if (Thread.currentThread() == owner) {
            tickNanos += dt;
            tickCalls++;
            if (dt > tickMaxCall) {
                tickMaxCall = dt;
            }
        }
        return r;
    }

    /**
     * Closes the current tick's removal time (called once a tick on the main thread, from
     * {@code ServerMap.preupdate}); {@code measured}: the tick that just ended is one of the
     * measured ticks, so its time goes into the totals.
     */
    public static void tick(boolean measured) {
        if (Thread.currentThread() != owner) {
            return;
        }
        if (measured) {
            winTicks++;
            winCalls += tickCalls;
            winNanos += tickNanos;
            if (tickNanos > winMaxTick) {
                winMaxTick = tickNanos;
            }
            if (tickMaxCall > winMaxCall) {
                winMaxCall = tickMaxCall;
            }
        }
        tickNanos = tickCalls = tickMaxCall = 0;
    }

    /** Every site seen and armed with {@link #ON}: the index may serve calls (on the owner thread). */
    private static boolean live() {
        return (mode & ON) != 0 && addE > 0 && removeE > 0 && addB > 0 && removeB > 0;
    }

    private static void add(Array<Object> a, Object e) {
        if (!live()) {
            a.add(e);
            return;
        }
        synchronized (LOCK) {
            a.add(e);
            if (Thread.currentThread() != owner) {
                otherThread++;
                invalidate(a);
                return;
            }
            Idx ix = find(a);
            if (ix == null) {
                // Built from the contents, which now include e.
                create(a);
                return;
            }
            if (!ix.valid) {
                return;
            }
            if (ix.pos.put(e, a.size - 1) != null) {
                // A second copy: the stock scan would find the first one. Stop using this index.
                duplicates++;
                ix.valid = false;
            }
        }
    }

    private static boolean remove(Array<Object> a, Object e, boolean identity) {
        if (!live()) {
            return a.removeValue(e, identity);
        }
        synchronized (LOCK) {
            if (Thread.currentThread() != owner || !identity || e == null || a.ordered) {
                if (Thread.currentThread() != owner) {
                    otherThread++;
                }
                stockPath++;
                boolean r = a.removeValue(e, identity);
                invalidate(a);
                return r;
            }
            Idx ix = find(a);
            if (ix == null) {
                ix = create(a);
            }
            if (!ix.valid && !rebuild(a, ix)) {
                stockPath++;
                return a.removeValue(e, true);
            }
            if (a.size > maxSize) {
                maxSize = a.size;
            }
            Integer p = ix.pos.get(e);
            if ((mode & VERIFY) != 0) {
                verifyChecked++;
                if (stockIndexOf(a, e) != (p == null ? -1 : p)) {
                    verifyDiffered++;
                }
            }
            int i = p == null ? -1 : p;
            if (checkPositions && (i < 0 || i >= a.size || a.items[i] != e)) {
                if (i < 0) {
                    missing++;
                } else {
                    stale++;
                }
                // Rebuild from the array itself, then trust nothing but a checked position.
                ix.valid = false;
                if (!rebuild(a, ix)) {
                    stockPath++;
                    return a.removeValue(e, true);
                }
                p = ix.pos.get(e);
                if (p == null) {
                    // Not in the array: the stock scan finds nothing and changes nothing.
                    return false;
                }
                i = p;
            }
            if (i < 0) {
                return false;
            }
            a.removeIndex(i);
            ix.pos.remove(e);
            if (i < a.size && (mode & CONTROL) == 0) {
                ix.pos.put(a.items[i], i);
            }
            indexed++;
            return true;
        }
    }

    /** This array's index, or null if it has none yet. */
    private static Idx find(Array<?> a) {
        if (a == lastArray) {
            return lastIdx;
        }
        Idx ix = INDEX.get(a);
        if (ix != null) {
            lastArray = a;
            lastIdx = ix;
        }
        return ix;
    }

    /** A new index for this array, built from its contents. */
    private static Idx create(Array<?> a) {
        if (INDEX.size() >= MAX_ARRAYS) {
            INDEX.clear();
            dropped++;
        }
        Idx ix = new Idx();
        INDEX.put(a, ix);
        rebuild(a, ix);
        lastArray = a;
        lastIdx = ix;
        return ix;
    }

    private static void invalidate(Array<?> a) {
        Idx ix = find(a);
        if (ix != null) {
            ix.valid = false;
            ix.pos.clear();
        }
    }

    /** Positions from the array's contents; false (and invalid) if it holds a second copy. */
    private static boolean rebuild(Array<?> a, Idx ix) {
        rebuilds++;
        rebuiltElements += a.size;
        ix.pos.clear();
        Object[] items = a.items;
        for (int i = 0; i < a.size; i++) {
            if (items[i] == null || ix.pos.put(items[i], i) != null) {
                duplicates++;
                ix.pos.clear();
                ix.valid = false;
                return false;
            }
        }
        ix.valid = true;
        return true;
    }

    /** The position {@code Array.removeValue(e, true)} would remove: the first identical one. */
    private static int stockIndexOf(Array<?> a, Object e) {
        Object[] items = a.items;
        for (int i = 0; i < a.size; i++) {
            if (items[i] == e) {
                return i;
            }
        }
        return -1;
    }

    private static int sat(long v) {
        return v > Integer.MAX_VALUE ? Integer.MAX_VALUE : (int) v;
    }

    /**
     * Counters, in this order: calls per site (engine add, engine remove, bucket add, bucket
     * remove), live (0/1), indexed removals, stock-path removals, missing positions, stale
     * positions, duplicates, rebuilds, elements rebuilt, calls from another thread, verify checked,
     * verify differed, largest array removed from, index drops; then ({@link #TIMED}) measured
     * ticks, removals in them, their total time in microseconds, the slowest tick's removal time
     * and the slowest single removal (microseconds).
     */
    public static void stats(int[] out) {
        synchronized (LOCK) {
            long[] v = {
                addE, removeE, addB, removeB, live() ? 1 : 0, indexed, stockPath, missing, stale,
                duplicates, rebuilds, rebuiltElements, otherThread, verifyChecked, verifyDiffered, maxSize, dropped,
                winTicks, winCalls, winNanos / 1000, winMaxTick / 1000, winMaxCall / 1000
            };
            for (int i = 0; i < Math.min(out.length, v.length); i++) {
                out[i] = sat(v[i]);
            }
        }
    }

    private static void resetCounters() {
        synchronized (LOCK) {
            addE = removeE = addB = removeB = 0;
            indexed = stockPath = missing = stale = duplicates = rebuilds = rebuiltElements = 0;
            otherThread = verifyChecked = verifyDiffered = dropped = 0;
            maxSize = 0;
            tickNanos = tickCalls = tickMaxCall = 0;
            winTicks = winCalls = winNanos = winMaxTick = winMaxCall = 0;
        }
    }
}
