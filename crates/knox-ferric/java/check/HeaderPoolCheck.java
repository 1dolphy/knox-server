import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Random;
import java.util.concurrent.ConcurrentLinkedDeque;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import knox.ferric.HeaderPool;
import zombie.util.io.BitHeader;
import zombie.util.io.BitHeaderRead;
import zombie.util.io.BitHeaderWrite;

/**
 * Checks knox.ferric.HeaderPool, the per-thread front of the game's BitHeader pools. Needs the
 * game jar on the class path. Exit 0 on success.
 *
 * <ul>
 *   <li>Pool rules on plain deques: a header released on a thread comes back on that thread
 *       (last in, first out) without touching the stock deque; another thread does not see it; a
 *       full stack gives the rest back to the stock deque, which other threads then take from;
 *       each deque has its own stack; off, every call is the stock deque's; threads past
 *       MAX_THREADS use the stock deque.
 *   <li>No header is handed out twice: eight threads take and give back headers 200 000 times
 *       each, every header carrying an in-use flag that must be clear when it is handed out.
 *   <li>Same bytes: a workload of nested headers of all four sizes, with flags, payload and reads
 *       back, is written once through the game's own BitHeader.allocWrite / allocRead / release
 *       and once through what ferric's redirects make of them (getHeader's poll is
 *       HeaderPool.poll; release() is reset() and HeaderPool.offer), with the game's real header
 *       classes and the game's real pool deques. The buffers must match byte for byte, as must
 *       every flag read back. Control: a pool that hands out a header without removing it (so a
 *       nested header shares its parent's) must give different bytes.
 * </ul>
 *
 *   javac -cp <game jar> -d <out> java/knox/ferric/HeaderPool.java
 *   java -cp <out>:<game jar> java/check/HeaderPoolCheck.java
 */
public final class HeaderPoolCheck {
    static int failures = 0;

    static void expect(boolean ok, String what) {
        if (!ok) {
            failures++;
            System.out.println("FAIL " + what);
        }
    }

    static int[] stats() {
        int[] s = new int[HeaderPool.OUT_LEN];
        HeaderPool.stats(s);
        return s;
    }

    /** Runs r on a new thread and waits for it. */
    static void onThread(Runnable r) throws InterruptedException {
        Thread t = new Thread(r);
        t.start();
        t.join();
    }

    // ---- the game's classes, reached the way the redirected bytecode reaches them ----

    static final BitHeader.HeaderSize[] SIZES = {
        BitHeader.HeaderSize.Byte, BitHeader.HeaderSize.Short, BitHeader.HeaderSize.Integer, BitHeader.HeaderSize.Long
    };
    static final String[] POOL_FIELDS = {"pool_byte", "pool_short", "pool_int", "pool_long"};
    static final String[] CLASSES = {"BitHeaderByte", "BitHeaderShort", "BitHeaderInt", "BitHeaderLong"};
    static final ConcurrentLinkedDeque<?>[] POOLS = new ConcurrentLinkedDeque<?>[4];
    static final Constructor<?>[] CTORS = new Constructor<?>[4];
    static Method setBuffer, setWrite, reset;

    static void reflect() throws Exception {
        for (int i = 0; i < 4; i++) {
            Field f = BitHeader.class.getDeclaredField(POOL_FIELDS[i]);
            f.setAccessible(true);
            POOLS[i] = (ConcurrentLinkedDeque<?>) f.get(null);
            Class<?> c = Class.forName("zombie.util.io.BitHeader$" + CLASSES[i]);
            CTORS[i] = c.getDeclaredConstructor();
            CTORS[i].setAccessible(true);
        }
        Class<?> base = Class.forName("zombie.util.io.BitHeader$BitHeaderBase");
        setBuffer = base.getDeclaredMethod("setBuffer", ByteBuffer.class);
        setWrite = base.getDeclaredMethod("setWrite", boolean.class);
        reset = base.getDeclaredMethod("reset");
        setBuffer.setAccessible(true);
        setWrite.setAccessible(true);
        reset.setAccessible(true);
    }

    /** How a workload gets and gives back headers. */
    interface Headers {
        BitHeaderWrite write(int size, ByteBuffer b) throws Exception;

        BitHeaderRead read(int size, ByteBuffer b) throws Exception;

        void release(int size, Object h) throws Exception;
    }

    /** The game's own calls. */
    static final Headers STOCK = new Headers() {
        public BitHeaderWrite write(int size, ByteBuffer b) {
            return BitHeader.allocWrite(SIZES[size], b);
        }

        public BitHeaderRead read(int size, ByteBuffer b) {
            return BitHeader.allocRead(SIZES[size], b);
        }

        public void release(int size, Object h) {
            ((BitHeaderWrite) h).release();
        }
    };

    /** getHeader with its poll redirected: the stock body around HeaderPool.poll. */
    static Object redirectedGetHeader(int size, ByteBuffer b, boolean write, boolean broken) throws Exception {
        Object o = broken ? brokenPoll(size) : HeaderPool.poll(POOLS[size]);
        if (o == null) {
            o = CTORS[size].newInstance();
        }
        setBuffer.invoke(o, b);
        setWrite.invoke(o, write);
        return o;
    }

    /** release() with its offer redirected: the stock body around HeaderPool.offer. */
    static void redirectedRelease(int size, Object h, boolean broken) throws Exception {
        reset.invoke(h);
        if (broken) {
            BROKEN.get(size).add(h);
        } else {
            HeaderPool.offer(POOLS[size], h);
        }
    }

    /** The control's pool: hands out the last header given back but keeps it listed. */
    static final List<List<Object>> BROKEN = List.of(new ArrayList<>(), new ArrayList<>(), new ArrayList<>(), new ArrayList<>());

    static Object brokenPoll(int size) {
        List<Object> l = BROKEN.get(size);
        return l.isEmpty() ? null : l.get(l.size() - 1);
    }

    static Headers redirected(boolean broken) {
        return new Headers() {
            public BitHeaderWrite write(int size, ByteBuffer b) throws Exception {
                BitHeaderWrite h = (BitHeaderWrite) redirectedGetHeader(size, b, true, broken);
                h.create(); // allocWrite(size, b) = allocWrite(size, b, false): create()
                return h;
            }

            public BitHeaderRead read(int size, ByteBuffer b) throws Exception {
                BitHeaderRead h = (BitHeaderRead) redirectedGetHeader(size, b, false, broken);
                h.read(); // allocRead(size, b) = allocRead(size, b, false): read()
                return h;
            }

            public void release(int size, Object h) throws Exception {
                redirectedRelease(size, h, broken);
            }
        };
    }

    /** Flag bits each size takes (the game rejects the sign bit). */
    static final int[] BITS = {7, 15, 31, 63};

    /** One record: a header, flags, payload and nested records; then written and given back. */
    static void record(Headers hs, ByteBuffer b, Random r, int depth, List<int[]> layout) throws Exception {
        int size = r.nextInt(4);
        BitHeaderWrite h = hs.write(size, b);
        long flags = 0;
        int items = 1 + r.nextInt(4);
        for (int k = 0; k < items; k++) {
            int bit = r.nextInt(BITS[size]);
            if (r.nextBoolean()) {
                if (size == 3) {
                    h.addFlags(1L << bit);
                } else {
                    h.addFlags(1 << bit);
                }
                flags |= 1L << bit;
            }
            b.putInt(r.nextInt());
            if (depth < 4 && r.nextInt(3) == 0) {
                record(hs, b, r, depth + 1, layout);
            }
        }
        int start = h.getStartPosition();
        h.write();
        layout.add(new int[] {start, size, (int) flags, (int) (flags >>> 32)});
        hs.release(size, h);
    }

    /** Writes the workload, then reads every header back; returns the buffer and the flags read. */
    static byte[] run(Headers hs, long seed) throws Exception {
        ByteBuffer b = ByteBuffer.allocate(1 << 22);
        Random r = new Random(seed);
        List<int[]> layout = new ArrayList<>();
        for (int i = 0; i < 4000; i++) {
            record(hs, b, r, 0, layout);
        }
        int end = b.position();
        StringBuilder got = new StringBuilder();
        for (int[] e : layout) {
            b.position(e[0]);
            BitHeaderRead h = hs.read(e[1], b);
            long flags = (e[2] & 0xffffffffL) | ((long) e[3] << 32);
            // equals, not hasFlags: 42.22.2's short header checks hasFlags against byte bounds.
            boolean all = e[1] == 3 ? h.equals(flags) : h.equals((int) flags);
            got.append(all ? '1' : '0').append(h.getLen());
            hs.release(e[1], h);
        }
        byte[] out = Arrays.copyOf(b.array(), end);
        byte[] tail = got.toString().getBytes();
        byte[] both = Arrays.copyOf(out, out.length + tail.length);
        System.arraycopy(tail, 0, both, out.length, tail.length);
        return both;
    }

    public static void main(String[] args) throws Exception {
        expect(HeaderPool.CAP >= 1 && HeaderPool.MAX_THREADS >= 2, "CAP or MAX_THREADS too small to check");

        // ---- pool rules on plain deques ----
        HeaderPool.testSetOn(true);
        ConcurrentLinkedDeque<Object> d = new ConcurrentLinkedDeque<>();
        ConcurrentLinkedDeque<Object> e = new ConcurrentLinkedDeque<>();
        Object a = new Object(), b2 = new Object();
        expect(HeaderPool.poll(d) == null, "an empty pool handed something out");
        HeaderPool.offer(d, a);
        HeaderPool.offer(d, b2);
        expect(d.isEmpty(), "offers on a thread with room reached the stock deque");
        expect(HeaderPool.poll(e) == null, "a header given back to one deque came out of another");
        expect(HeaderPool.poll(d) == b2 && HeaderPool.poll(d) == a, "not last in, first out on the same thread");
        expect(HeaderPool.poll(d) == null, "a header handed out twice");

        // Another thread does not see this thread's stack.
        HeaderPool.offer(d, a);
        Object[] seen = new Object[1];
        onThread(() -> seen[0] = HeaderPool.poll(d));
        expect(seen[0] == null, "another thread took a header from this thread's stack");
        expect(HeaderPool.poll(d) == a, "this thread lost its header");

        // A full stack gives the rest back to the stock deque; another thread takes from there.
        List<Object> mine = new ArrayList<>();
        for (int i = 0; i < HeaderPool.CAP + 3; i++) {
            Object o = new Object();
            mine.add(o);
            HeaderPool.offer(d, o);
        }
        expect(d.size() == 3, "past CAP, the stock deque holds " + d.size() + ", not 3");
        Object[] took = new Object[4];
        onThread(() -> {
            for (int i = 0; i < 4; i++) {
                took[i] = HeaderPool.poll(d);
            }
        });
        expect(took[0] == mine.get(HeaderPool.CAP) && took[1] == mine.get(HeaderPool.CAP + 1)
                && took[2] == mine.get(HeaderPool.CAP + 2) && took[3] == null,
                "another thread did not get the overflow from the stock deque, in order");
        for (int i = HeaderPool.CAP - 1; i >= 0; i--) {
            if (HeaderPool.poll(d) != mine.get(i)) {
                expect(false, "this thread's stack lost header " + i);
                break;
            }
        }
        expect(HeaderPool.poll(d) == null, "this thread's stack held more than CAP");

        int[] s = stats();
        expect(s[0] == 1, "stats: not on");
        expect(s[3] >= HeaderPool.CAP + 3 && s[4] == 3 && s[7] == 3, "stats: local/shared counts " + Arrays.toString(s));

        // Off: every call is the stock deque's.
        HeaderPool.testSetOn(false);
        int offBefore = stats()[8];
        HeaderPool.offer(d, a);
        expect(d.size() == 1 && d.peekFirst() == a, "off, an offer did not reach the stock deque");
        expect(HeaderPool.poll(d) == a && d.isEmpty(), "off, a poll did not come from the stock deque");
        expect(stats()[8] == offBefore + 2, "off calls not counted");
        expect(stats()[0] == 0, "stats: on while off");
        HeaderPool.testSetOn(true);

        // ---- no header handed out twice, eight threads ----
        ConcurrentLinkedDeque<Object> shared = new ConcurrentLinkedDeque<>();
        AtomicInteger twice = new AtomicInteger(), made = new AtomicInteger();
        Thread[] ts = new Thread[8];
        for (int t = 0; t < ts.length; t++) {
            final int seed = t;
            ts[t] = new Thread(() -> {
                Random r = new Random(seed);
                List<AtomicBoolean> held = new ArrayList<>();
                for (int i = 0; i < 200_000; i++) {
                    if (held.isEmpty() || (held.size() < 40 && r.nextBoolean())) {
                        Object o = HeaderPool.poll(shared);
                        AtomicBoolean h = o == null ? new AtomicBoolean() : (AtomicBoolean) o;
                        if (o == null) {
                            made.incrementAndGet();
                        }
                        if (!h.compareAndSet(false, true)) {
                            twice.incrementAndGet();
                        }
                        held.add(h);
                    } else {
                        // Give back a random one, sometimes through the stock deque (as a header
                        // taken on one thread and released on another would arrive).
                        AtomicBoolean h = held.remove(r.nextInt(held.size()));
                        h.set(false);
                        if (r.nextInt(8) == 0) {
                            shared.offer(h);
                        } else {
                            HeaderPool.offer(shared, h);
                        }
                    }
                }
                for (AtomicBoolean h : held) {
                    h.set(false);
                    HeaderPool.offer(shared, h);
                }
            });
        }
        for (Thread t : ts) {
            t.start();
        }
        for (Thread t : ts) {
            t.join();
        }
        expect(twice.get() == 0, twice.get() + " headers handed out while in use");
        expect(made.get() < 8 * 200_000 / 4, "the pool reused almost nothing: " + made.get() + " made");

        // ---- same bytes as the game's own calls ----
        reflect();
        for (ConcurrentLinkedDeque<?> p : POOLS) {
            expect(p.isEmpty(), "the game's pool was not empty at the start");
        }
        byte[] stock = run(STOCK, 42);
        int reusedBefore = stats()[3];
        byte[] pooled = run(redirected(false), 42);
        int reused = stats()[3] - reusedBefore;
        expect(stock.length > 100_000, "the workload wrote only " + stock.length + " bytes");
        expect(Arrays.equals(stock, pooled), "pooled headers wrote other bytes than the game's own calls");
        byte[] stock2 = run(STOCK, 7);
        byte[] pooled2 = run(redirected(false), 7);
        expect(Arrays.equals(stock2, pooled2), "second seed: pooled headers wrote other bytes");
        // The pooled run reused headers (it is not "new every time").
        expect(reused > 10_000, "the pooled workload served only " + reused + " headers from the thread's stack");
        // Control: a pool that hands out a header without removing it must show.
        // (It shows either as other bytes or as the game's own check throwing: a nested header that
        // is its parent leaves the parent a read header.)
        String control;
        try {
            control = Arrays.equals(stock, run(redirected(true), 42)) ? null : "other bytes";
        } catch (RuntimeException ex) {
            control = ex.getMessage() != null && ex.getMessage().startsWith("BitHeader ->") ? "the game threw: " + ex.getMessage() : null;
            if (control == null) {
                throw ex;
            }
        }
        expect(control != null, "control: a pool that hands out a header twice wrote the same bytes");

        // ---- threads past MAX_THREADS use the stock deque ----
        ConcurrentLinkedDeque<Object> late = new ConcurrentLinkedDeque<>();
        int threadsBefore = stats()[1];
        int spawn = Math.max(0, HeaderPool.MAX_THREADS - threadsBefore) + 2;
        AtomicInteger stockOffers = new AtomicInteger();
        for (int i = 0; i < spawn; i++) {
            onThread(() -> {
                int before = late.size();
                HeaderPool.offer(late, new Object());
                if (late.size() == before + 1) {
                    stockOffers.incrementAndGet();
                }
            });
        }
        s = stats();
        expect(s[1] == threadsBefore + spawn, "threads counted " + s[1] + ", not " + (threadsBefore + spawn));
        expect(s[2] == s[1] - HeaderPool.MAX_THREADS && s[2] >= 2, "unpooled threads " + s[2] + " of " + s[1]);
        expect(stockOffers.get() == s[2] - Math.max(0, threadsBefore - HeaderPool.MAX_THREADS),
                "threads past MAX_THREADS kept headers: " + stockOffers.get() + " went to the stock deque");

        if (failures == 0) {
            System.out.println("HeaderPoolCheck: OK (" + stock.length + " bytes written alike; control: " + control + "; "
                    + reused + " headers reused from the thread's own stack in one pooled run)");
        } else {
            System.exit(1);
        }
    }
}
