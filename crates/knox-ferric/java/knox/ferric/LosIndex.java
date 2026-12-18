package knox.ferric;

import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.util.ArrayList;
import java.util.IdentityHashMap;
import zombie.characters.IsoPlayer;
import zombie.iso.IsoGridSquare;
import zombie.iso.LosUtil;
import zombie.network.ServerLOS;

/**
 * {@code ServerLOS.isCouldSee} without walking every player's LOS record (wall 0m,
 * {@code KNOX_FERRIC_LOS_INDEX=1}).
 *
 * <p>42.22.2's {@code ServerLOS.isCouldSee(player, square)} starts with the private
 * {@code findData(player)}, which walks {@code playersMain} (one {@code PlayerData} per player)
 * for the first record whose {@code player == player}. {@code IsoPlayer.updateLOS} asks it for
 * every object it looks at, so at 500 players {@code findData} under {@code isCouldSee} was 1.8% of
 * the main thread (JFR, B3 profile).
 *
 * <p>Only {@code addPlayer} and {@code removePlayer} change {@code playersMain} (the LOS thread
 * copies it under the lock); {@code addPlayer} adds a record only when {@code findData} finds none,
 * so each player has at most one; {@code PlayerData.player} is set only by its constructor. This
 * class remembers the position at which it last found each player's record and checks it against
 * the list ({@code list.get(i).player == player}): a record that is there is the only one, so it
 * is the stock answer. Otherwise it walks as stock does. The rest of {@code isCouldSee} is
 * transcribed from its bytecode, reading the same fields in the same order (through private-lookup
 * getters: {@code PlayerData} is package-private).
 *
 * <p>Verify ({@code KNOX_FERRIC_LOS_INDEX_VERIFY=1}): every answer is also asked of the stock
 * {@code isCouldSee} and compared. Calls from a thread other than the first caller's take the stock
 * path. Off (the redirects in place, the switch not "1"): every call is the stock method, counted.
 */
public final class LosIndex {
    /** {@link #stats} length. */
    public static final int OUT_LEN = 12;
    /** Remembered players beyond twice the list's size before they are all forgotten. */
    static final int SLACK = 64;
    /** {@code ServerLOS.PD_SIZE_IN_SQUARES} (a compile-time constant there: 96). */
    static final int PD = 96;

    static volatile boolean on = "1".equals(System.getenv("KNOX_FERRIC_LOS_INDEX"));

    public static void setEnabled(boolean enabled) {
        on = enabled;
    }
    static volatile boolean verify = "1".equals(System.getenv("KNOX_FERRIC_LOS_INDEX_VERIFY"));
    /** The check's negative control: trust a remembered position without looking. */
    public static boolean trustStale = false;

    /** A record's player; the stock one reads {@code PlayerData.player}. */
    public interface PlayerOf {
        Object of(Object record) throws Throwable;
    }

    private static final MethodHandle MAIN, PLAYER, PX, PY, PZ, VISIBLE;
    private static final Throwable LOOKUP_FAILED;

    static {
        MethodHandle main = null, player = null, px = null, py = null, pz = null, visible = null;
        Throwable failed = null;
        try {
            Class<?> d = Class.forName("zombie.network.ServerLOS$PlayerData");
            MethodHandles.Lookup ld = MethodHandles.privateLookupIn(d, MethodHandles.lookup());
            MethodType toInt = MethodType.methodType(int.class, Object.class);
            main = MethodHandles.privateLookupIn(ServerLOS.class, MethodHandles.lookup())
                    .findGetter(ServerLOS.class, "playersMain", ArrayList.class)
                    .asType(MethodType.methodType(ArrayList.class, Object.class));
            player = ld.findGetter(d, "player", IsoPlayer.class).asType(MethodType.methodType(Object.class, Object.class));
            px = ld.findGetter(d, "px", int.class).asType(toInt);
            py = ld.findGetter(d, "py", int.class).asType(toInt);
            pz = ld.findGetter(d, "pz", int.class).asType(toInt);
            visible = ld.findGetter(d, "visible", boolean[][][].class).asType(MethodType.methodType(boolean[][][].class, Object.class));
        } catch (Throwable t) {
            failed = t;
        }
        MAIN = main;
        PLAYER = player;
        PX = px;
        PY = py;
        PZ = pz;
        VISIBLE = visible;
        LOOKUP_FAILED = failed;
    }

    private static final PlayerOf STOCK_PLAYER = r -> (Object) PLAYER.invokeExact(r);

    private static Thread owner;
    private static final IdentityHashMap<Object, int[]> POS = new IdentityHashMap<>();
    private static Object lastKey = new Object();
    private static int[] lastPos;
    static long calls, stockPath, otherThread, atRemembered, scanned, absent, forgets, verifyChecked, verifyDiffered;

    private LosIndex() {}

    /** Whether the private lookups resolved (the check asks; the server reports it). */
    public static Throwable lookupFailed() {
        return LOOKUP_FAILED;
    }

    /**
     * {@code findData}'s answer: the first record in {@code list} whose player is {@code p}, or
     * null. From the remembered position when the record is still there, else by walking.
     */
    public static Object find(ArrayList<?> list, Object p, PlayerOf of) throws Throwable {
        int n = list.size();
        int[] h = p == lastKey ? lastPos : POS.get(p);
        if (h != null) {
            int i = h[0];
            if (i < n) {
                Object r = list.get(i);
                if (trustStale || of.of(r) == p) {
                    atRemembered++;
                    lastKey = p;
                    lastPos = h;
                    return r;
                }
            }
        }
        for (int i = 0; i < n; i++) {
            Object r = list.get(i);
            if (of.of(r) == p) {
                scanned++;
                if (h == null) {
                    if (POS.size() > 2 * n + SLACK) {
                        POS.clear();
                        forgets++;
                    }
                    h = new int[1];
                    POS.put(p, h);
                }
                h[0] = i;
                lastKey = p;
                lastPos = h;
                return r;
            }
        }
        absent++;
        return null;
    }

    /** Replaces {@code los.isCouldSee(p, sq)} in its four callers. */
    public static boolean isCouldSee(ServerLOS los, IsoPlayer p, IsoGridSquare sq) {
        calls++;
        if (!on || LOOKUP_FAILED != null || los == null) {
            stockPath++;
            return los.isCouldSee(p, sq); // a null ServerLOS throws as the stock call would
        }
        Thread t = Thread.currentThread();
        if (owner == null) {
            synchronized (LosIndex.class) {
                if (owner == null) {
                    owner = t;
                }
            }
        }
        if (t != owner) {
            otherThread++;
            return los.isCouldSee(p, sq);
        }
        boolean r;
        try {
            Object d = find((ArrayList<?>) MAIN.invokeExact((Object) los), p, STOCK_PLAYER);
            r = false;
            if (d != null) {
                int bx = (int) PX.invokeExact(d) - PD / 2;
                int by = (int) PY.invokeExact(d) - PD / 2;
                int bz = (int) PZ.invokeExact(d) - LosUtil.sizeZ / 2;
                int x = sq.x - bx, y = sq.y - by, z = sq.z - bz;
                if (x >= 0 && x < PD && y >= 0 && y < PD && z >= 0 && z < LosUtil.sizeZ) {
                    r = ((boolean[][][]) VISIBLE.invokeExact(d))[x][y][z];
                }
            }
        } catch (RuntimeException | Error e) {
            throw e; // what the stock body would throw at the same read (a null square, say)
        } catch (Throwable e) {
            throw new IllegalStateException(e);
        }
        if (verify) {
            verifyChecked++;
            if (r != los.isCouldSee(p, sq)) {
                verifyDiffered++;
            }
        }
        return r;
    }

    /**
     * on, verify, calls, stock path, other thread, at the remembered position, walked, absent,
     * forgets, verify checked, verify differed, lookup failed.
     */
    public static void stats(int[] out) {
        long[] v = {on ? 1 : 0, verify ? 1 : 0, calls, stockPath, otherThread, atRemembered, scanned, absent, forgets,
                verifyChecked, verifyDiffered, LOOKUP_FAILED == null ? 0 : 1};
        for (int i = 0; i < OUT_LEN && i < out.length; i++) {
            out[i] = (int) Math.min(Integer.MAX_VALUE, v[i]);
        }
    }

    /** For the check: switch and forget without the environment. */
    public static void testReset(boolean onValue, boolean verifyValue) {
        on = onValue;
        verify = verifyValue;
        trustStale = false;
        POS.clear();
        lastKey = new Object();
        lastPos = null;
        owner = null;
        calls = stockPath = otherThread = atRemembered = scanned = absent = forgets = verifyChecked = verifyDiffered = 0;
    }
}
