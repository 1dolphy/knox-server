package knox.ferric;

import java.util.concurrent.ConcurrentLinkedDeque;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * Per-thread free lists in front of the game's {@code BitHeader} pools (wall 0h,
 * {@code KNOX_FERRIC_HEADER_POOL=1}).
 *
 * <p>42.22.2 keeps four {@code ConcurrentLinkedDeque}s of reusable bit headers (byte, short, int,
 * long), shared by the main thread, {@code LoadChunk} and {@code SaveChunk}. Every object and
 * square written for a chunk download takes one and gives it back. At 300 players the main
 * thread spent about 4.4% of its samples inside {@code ConcurrentLinkedDeque.poll} (JFR, part 4
 * series 8).
 *
 * <p>ferric redirects the four {@code poll} calls in {@code BitHeader.getHeader} to
 * {@link #poll} and the {@code offer} call in each header's {@code release()} to {@link #offer}.
 * Each thread keeps its own stack per deque, up to {@link #CAP} headers. A thread whose stack is
 * empty takes from the stock deque; a thread whose stack is full gives back to it. Headers taken
 * on one thread and released on another therefore still reach other threads through the stock
 * deque. Only the first {@link #MAX_THREADS} threads get stacks; later ones use the stock deque
 * as before, so the memory held is bounded (at most MAX_THREADS x 4 x CAP small objects).
 *
 * <p>Nothing written changes. Stock {@code release()} resets a header (buffer, write flag, start
 * position, the header bits) before it offers it, and {@code getHeader} sets the buffer and the
 * write flag on whatever it gets back, so every pooled header is interchangeable with any other
 * and with a new one (stock makes a new one whenever its deque is empty).
 *
 * <p>Off (the redirects in place, {@code KNOX_FERRIC_HEADER_POOL} not "1"): every call goes to
 * the stock deque, counted the same way.
 *
 * <p>B3a (500 players: {@code poll} and {@code offer} were about 2% of the main thread, most of it
 * {@code ThreadLocal.get} and {@code ArrayDeque}): the last caller's stacks are kept in a plain
 * static field and used again while the same thread calls, and each stack is a plain array.
 * The field is read without a lock; that is safe because {@link Local#owner} is final, so any
 * {@code Local} a thread reads there is fully built, and a thread uses it only if it is its own.
 */
public final class HeaderPool {
    /** Headers each thread keeps per deque before giving back to the stock deque. */
    public static final int CAP = 256;
    /** Threads that get their own stacks. */
    public static final int MAX_THREADS = 32;
    /** {@link #stats} length. */
    public static final int OUT_LEN = 9;

    /** Written only at class load and by {@link #testSetOn} (the check's own thread). */
    static boolean on = "1".equals(System.getenv("KNOX_FERRIC_HEADER_POOL"));

    private static final ConcurrentLinkedQueue<Local> ALL = new ConcurrentLinkedQueue<>();
    private static final AtomicInteger POOLED = new AtomicInteger();
    private static final ThreadLocal<Local> LOCAL = ThreadLocal.withInitial(() -> {
        Local l = new Local(Thread.currentThread(), POOLED.getAndIncrement() < MAX_THREADS);
        ALL.add(l);
        return l;
    });
    /** The last caller's {@code Local} (see the class comment for why a plain field is safe). */
    private static Local last;

    private static Local local() {
        Local l = last;
        if (l == null || l.owner != Thread.currentThread()) {
            l = LOCAL.get();
            last = l;
        }
        return l;
    }

    private HeaderPool() {}

    /** One thread's stacks (one per stock deque, matched by identity) and its counters. */
    static final class Local {
        final Thread owner;
        final boolean pooled;
        final Object[] keys = new Object[4];
        final Object[][] stacks = new Object[4][];
        final int[] tops = new int[4];
        int n;
        long localPolls, sharedPolls, emptyPolls, localOffers, sharedOffers, offCalls;

        Local(Thread owner, boolean pooled) {
            this.owner = owner;
            this.pooled = pooled;
        }

        /** This thread's stack index for deque {@code d}; -1 for an unpooled thread or a fifth deque. */
        int slot(Object d) {
            if (!pooled) {
                return -1;
            }
            for (int i = 0; i < n; i++) {
                if (keys[i] == d) {
                    return i;
                }
            }
            if (n == keys.length) {
                return -1;
            }
            keys[n] = d;
            stacks[n] = new Object[CAP];
            return n++;
        }
    }

    /** Replaces {@code d.poll()} in {@code BitHeader.getHeader}: null means "make a new one". */
    public static Object poll(ConcurrentLinkedDeque<?> d) {
        Local l = local();
        if (!on) {
            l.offCalls++;
            return d.poll();
        }
        int s = l.slot(d);
        if (s >= 0 && l.tops[s] > 0) {
            Object[] st = l.stacks[s];
            int t = --l.tops[s];
            Object o = st[t];
            st[t] = null;
            l.localPolls++;
            return o;
        }
        Object o = d.poll();
        if (o != null) {
            l.sharedPolls++;
        } else {
            l.emptyPolls++;
        }
        return o;
    }

    /** Replaces {@code d.offer(this)} in each header's {@code release()}. */
    @SuppressWarnings("unchecked")
    public static boolean offer(ConcurrentLinkedDeque<?> d, Object o) {
        Local l = local();
        if (!on) {
            l.offCalls++;
            return ((ConcurrentLinkedDeque<Object>) d).offer(o);
        }
        int s = l.slot(d);
        if (s >= 0 && l.tops[s] < CAP) {
            l.stacks[s][l.tops[s]++] = o;
            l.localOffers++;
            return true;
        }
        l.sharedOffers++;
        return ((ConcurrentLinkedDeque<Object>) d).offer(o);
    }

    /**
     * Counters summed over every thread that called in: on, threads, threads without stacks, polls
     * served from the thread's own stack, from the stock deque, from neither (the game then makes
     * a new header), offers kept, offers given back to the stock deque, and calls while off.
     * Saturated at {@code Integer.MAX_VALUE}. Other threads' counters are read without a lock: the
     * results are read after the measured ticks, where a count a few calls behind does not matter.
     */
    public static void stats(int[] out) {
        long threads = 0, unpooled = 0, lp = 0, sp = 0, ep = 0, lo = 0, so = 0, off = 0;
        for (Local l : ALL) {
            threads++;
            unpooled += l.pooled ? 0 : 1;
            lp += l.localPolls;
            sp += l.sharedPolls;
            ep += l.emptyPolls;
            lo += l.localOffers;
            so += l.sharedOffers;
            off += l.offCalls;
        }
        long[] v = {on ? 1 : 0, threads, unpooled, lp, sp, ep, lo, so, off};
        for (int i = 0; i < OUT_LEN && i < out.length; i++) {
            out[i] = (int) Math.min(Integer.MAX_VALUE, v[i]);
        }
    }

    /** For the check (java/check/HeaderPoolCheck.java): switch without the environment. */
    public static void testSetOn(boolean v) {
        on = v;
    }
}
