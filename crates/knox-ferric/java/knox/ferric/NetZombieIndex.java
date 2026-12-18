package knox.ferric;

import java.util.IdentityHashMap;
import zombie.network.IConnection;
import zombie.popman.NetworkZombieList;

/**
 * {@code NetworkZombieList.getNetworkZombie} without walking every connection's entry (wall 0l,
 * {@code KNOX_FERRIC_NET_ZOMBIE_INDEX=1}).
 *
 * <p>42.22.2 keeps one {@code NetworkZombie} entry per connection in a {@code LinkedList}, and
 * {@code getNetworkZombie(c)} walks it for the entry whose {@code connection == c}, appending a
 * new one when none matches. {@code NetworkZombiePacker.getZombieData} and
 * {@code NetworkZombieManager.getZombieAuth} each ask once per connection per tick, so at 500
 * players that is about 2 x 500 x 250 steps a tick: 1.7% of the main thread (JFR, B3 profile).
 *
 * <p>The list only grows. The only game code that names the field is {@code getNetworkZombie}
 * itself (every class in the jar searched for the field's name), and it only appends; an
 * entry's {@code connection} is final. So once the stock method has returned a connection's
 * entry, that entry is its answer for the rest of the run. This class remembers it by identity
 * and asks the stock method only for a connection it has not seen yet (a connection whose entry
 * a stock caller made is found by that first stock call).
 *
 * <p>Verify ({@code KNOX_FERRIC_NET_ZOMBIE_VERIFY=1}): every remembered answer is also asked of
 * the stock method (for a connection with an entry that only walks) and compared by identity.
 * Off (the redirect in place, the switch not "1"): every call is the stock method's, counted.
 */
public final class NetZombieIndex {
    /** {@link #stats} length. */
    public static final int OUT_LEN = 8;
    /** Lists remembered (the game has two: the packer's requests and the manager's owners). */
    static final int LISTS = 4;

    static volatile boolean on = "1".equals(System.getenv("KNOX_FERRIC_NET_ZOMBIE_INDEX"));

    public static void setEnabled(boolean enabled) {
        on = enabled;
    }
    static volatile boolean verify = "1".equals(System.getenv("KNOX_FERRIC_NET_ZOMBIE_VERIFY"));

    private static final Object[] LIST = new Object[LISTS];
    @SuppressWarnings("unchecked")
    private static final IdentityHashMap<IConnection, NetworkZombieList.NetworkZombie>[] MAP = new IdentityHashMap[LISTS];
    private static int lists;
    static long calls, stockPath, hits, misses, verifyChecked, verifyDiffered;

    private NetZombieIndex() {}

    private static IdentityHashMap<IConnection, NetworkZombieList.NetworkZombie> map(NetworkZombieList l) {
        for (int i = 0; i < lists; i++) {
            if (LIST[i] == l) {
                return MAP[i];
            }
        }
        if (lists == LISTS) {
            return null;
        }
        LIST[lists] = l;
        MAP[lists] = new IdentityHashMap<>();
        return MAP[lists++];
    }

    /** Replaces {@code l.getNetworkZombie(c)}. */
    public static NetworkZombieList.NetworkZombie get(NetworkZombieList l, IConnection c) {
        synchronized (NetZombieIndex.class) {
            calls++;
            IdentityHashMap<IConnection, NetworkZombieList.NetworkZombie> m = (!on || l == null || c == null) ? null : map(l);
            if (m == null) {
                stockPath++;
                return l.getNetworkZombie(c); // a null list throws as the stock call would
            }
            NetworkZombieList.NetworkZombie z = m.get(c);
            if (z == null) {
                misses++;
                z = l.getNetworkZombie(c);
                m.put(c, z);
                return z;
            }
            hits++;
            if (verify) {
                verifyChecked++;
                if (l.getNetworkZombie(c) != z) {
                    verifyDiffered++;
                }
            }
            return z;
        }
    }

    /** on, verify, calls, stock path, hits, misses (first sight), verify checked, verify differed. */
    public static void stats(int[] out) {
        long[] v;
        synchronized (NetZombieIndex.class) {
            v = new long[] {on ? 1 : 0, verify ? 1 : 0, calls, stockPath, hits, misses, verifyChecked, verifyDiffered};
        }
        for (int i = 0; i < OUT_LEN && i < out.length; i++) {
            out[i] = (int) Math.min(Integer.MAX_VALUE, v[i]);
        }
    }

    /** For the check (java/check/NetZombieIndexCheck.java): switch and forget without the environment. */
    public static void testSet(boolean onValue, boolean verifyValue) {
        synchronized (NetZombieIndex.class) {
            on = onValue;
            verify = verifyValue;
            for (int i = 0; i < LISTS; i++) {
                LIST[i] = null;
                MAP[i] = null;
            }
            lists = 0;
            calls = stockPath = hits = misses = verifyChecked = verifyDiffered = 0;
        }
    }
}
