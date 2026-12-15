import java.lang.reflect.Proxy;
import java.util.ArrayList;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Random;
import knox.ferric.NetZombieIndex;
import zombie.network.IConnection;
import zombie.popman.NetworkZombieList;

/**
 * Checks knox.ferric.NetZombieIndex against the game's own NetworkZombieList (wall 0l). Needs the
 * game jar on the class path. Exit 0 on success.
 *
 * <ul>
 *   <li>Same answers: two lists, 600 connections, 400 000 asks in a game-shaped order (each
 *       connection asked every round, new ones joining, some asked first by a stock caller), once
 *       through the index and once through the stock method on twin lists. Every answer must be
 *       the entry the stock method gives (by identity: the index's answer must be in its own list
 *       at the stock position), and the lists must end the same length.
 *   <li>Verify mode: 0 differed over the same run, with every remembered answer checked.
 *   <li>Control: an index that remembers by a 64-bucket hash instead of identity (connections
 *       collide) must give wrong answers, and the same comparison must see them.
 * </ul>
 *
 *   javac -cp <game jar> -d <out> java/knox/ferric/NetZombieIndex.java
 *   java -cp <out>:<game jar> java/check/NetZombieIndexCheck.java
 */
public class NetZombieIndexCheck {
    static int failures;

    static void expect(boolean ok, String what) {
        if (!ok) {
            failures++;
            System.out.println("FAIL: " + what);
        }
    }

    static IConnection conn(int id) {
        return (IConnection) Proxy.newProxyInstance(IConnection.class.getClassLoader(), new Class<?>[] {IConnection.class}, (p, m, a) -> {
            switch (m.getName()) {
                case "hashCode": return System.identityHashCode(p);
                case "equals": return p == a[0];
                case "toString": return "conn" + id;
                default: throw new UnsupportedOperationException(m.getName());
            }
        });
    }

    interface Lookup {
        NetworkZombieList.NetworkZombie get(NetworkZombieList l, IConnection c);
    }

    /** One game-shaped run: returns the number of answers that were not the stock method's. */
    static long run(Lookup ask, long seed, List<IConnection> conns, int asks, int[] lengths) {
        Random r = new Random(seed);
        NetworkZombieList a = new NetworkZombieList(), b = new NetworkZombieList();
        NetworkZombieList sa = new NetworkZombieList(), sb = new NetworkZombieList();
        IdentityHashMap<NetworkZombieList.NetworkZombie, NetworkZombieList.NetworkZombie> twin = new IdentityHashMap<>();
        IdentityHashMap<NetworkZombieList.NetworkZombie, NetworkZombieList.NetworkZombie> back = new IdentityHashMap<>();
        long wrong = 0;
        int joined = 50;
        for (int k = 0; k < asks; k++) {
            if (joined < conns.size() && r.nextInt(500) == 0) {
                joined++;
            }
            IConnection c = conns.get(k % joined);
            boolean first = r.nextBoolean();
            NetworkZombieList l = first ? a : b, s = first ? sa : sb;
            NetworkZombieList.NetworkZombie got;
            if (r.nextInt(50) == 0) {
                got = l.getNetworkZombie(c); // a stock caller (moveZombie, recheck) left as it is
            } else {
                got = ask.get(l, c);
            }
            NetworkZombieList.NetworkZombie stock = s.getNetworkZombie(c);
            // A right index pairs each of its lists' entries with exactly one stock entry.
            NetworkZombieList.NetworkZombie seen = twin.putIfAbsent(got, stock);
            NetworkZombieList.NetworkZombie from = back.putIfAbsent(stock, got);
            if ((seen != null && seen != stock) || (from != null && from != got)) {
                wrong++;
            }
        }
        lengths[0] = size(a) + size(b);
        lengths[1] = size(sa) + size(sb);
        return wrong;
    }

    static int size(NetworkZombieList l) {
        int n = 0;
        // Count entries through the public method's own effect: a fresh connection adds one.
        try {
            java.lang.reflect.Field f = NetworkZombieList.class.getDeclaredField("networkZombies");
            f.setAccessible(true);
            n = ((java.util.LinkedList<?>) f.get(l)).size();
        } catch (ReflectiveOperationException e) {
            n = -1;
        }
        return n;
    }

    public static void main(String[] args) {
        List<IConnection> conns = new ArrayList<>();
        for (int i = 0; i < 600; i++) {
            conns.add(conn(i));
        }
        int[] len = new int[2];

        NetZombieIndex.testSet(true, false);
        long wrong = run(NetZombieIndex::get, 7, conns, 400_000, len);
        expect(wrong == 0, "index answers differed from stock: " + wrong);
        expect(len[0] == len[1] && len[0] > 0, "list lengths " + len[0] + " vs stock " + len[1]);
        int[] s = new int[NetZombieIndex.OUT_LEN];
        NetZombieIndex.stats(s);
        expect(s[0] == 1 && s[2] > 380_000 && s[3] == 0 && s[4] > s[5] && s[5] > 0, "stats " + java.util.Arrays.toString(s));
        long hits = s[4];

        NetZombieIndex.testSet(true, true);
        wrong = run(NetZombieIndex::get, 7, conns, 400_000, len);
        NetZombieIndex.stats(s);
        expect(wrong == 0 && s[6] == s[4] && s[6] > 0 && s[7] == 0, "verify: wrong " + wrong + " stats " + java.util.Arrays.toString(s));

        NetZombieIndex.testSet(false, false);
        wrong = run(NetZombieIndex::get, 7, conns, 50_000, len);
        NetZombieIndex.stats(s);
        expect(wrong == 0 && s[3] == s[2] && s[4] == 0, "off: every call stock " + java.util.Arrays.toString(s));

        // Control: remembering by a 64-bucket hash, connections collide and get each other's entry.
        IdentityHashMap<NetworkZombieList, NetworkZombieList.NetworkZombie[]> buckets = new IdentityHashMap<>();
        Lookup broken = (l, c) -> {
            NetworkZombieList.NetworkZombie[] t = buckets.computeIfAbsent(l, k -> new NetworkZombieList.NetworkZombie[64]);
            int h = System.identityHashCode(c) & 63;
            if (t[h] == null) {
                t[h] = l.getNetworkZombie(c);
            }
            return t[h];
        };
        long controlWrong = run(broken, 7, conns, 400_000, len);
        expect(controlWrong > 1000, "control: a colliding index was not caught (" + controlWrong + " wrong)");

        // Cost at 500 connections in one list: stock walk against the index.
        NetworkZombieList l = new NetworkZombieList();
        for (int i = 0; i < 500; i++) {
            l.getNetworkZombie(conns.get(i));
        }
        NetZombieIndex.testSet(true, false);
        long sink = 0, stockNs = 0, indexNs = 0;
        for (int round = 0; round < 5; round++) {
            long t0 = System.nanoTime();
            for (int k = 0; k < 200_000; k++) {
                sink += System.identityHashCode(l.getNetworkZombie(conns.get(k % 500))) & 1;
            }
            long t1 = System.nanoTime();
            for (int k = 0; k < 200_000; k++) {
                sink += System.identityHashCode(NetZombieIndex.get(l, conns.get(k % 500))) & 1;
            }
            long t2 = System.nanoTime();
            stockNs = (t1 - t0) / 200_000;
            indexNs = (t2 - t1) / 200_000;
        }
        if (failures > 0) {
            System.out.println("NetZombieIndexCheck: FAILED (" + failures + ")");
            System.exit(1);
        }
        System.out.printf("NetZombieIndexCheck: OK (400000 asks, 0 differed, %d remembered answers; verify 0 differed; control: %d wrong caught; 500 connections: stock %d ns, index %d ns per ask) %d%n",
                hits, controlWrong, stockNs, indexNs, sink & 1);
    }
}
