package knox.ferric;

import java.util.ArrayList;
import java.util.List;

import zombie.characters.IsoPlayer;
import zombie.characters.IsoZombie;
import zombie.core.raknet.UdpConnection;
import zombie.iso.IsoWorld;
import zombie.network.GameServer;
import zombie.network.ServerOptions;
import zombie.popman.NetworkZombieManager;

/**
 * knox-ferric's zombie-ownership filter (`KNOX_FERRIC_AUTH_FILTER=1`, `auth_hook.rs`), for Project
 * Zomboid 42.22.2.
 *
 * <p>Every tick, {@code NetworkZombiePacker.updateAuth()} calls
 * {@code NetworkZombieManager.updateAuth(zombie)} for every zombie in the cell. For a zombie whose
 * owner was not changed in the last two seconds, that walks every connection and every player in
 * it and asks {@code IsoPlayer.getRelevantAndDistance}, which is finite only inside a square box
 * around the player. That is zombies times players per tick. ferric's {@code redirect_call} sends
 * those calls here:
 *
 * <ul>
 *   <li>the one {@code NetworkZombieManager.updateAuth(IsoZombie)} call in
 *       {@code NetworkZombiePacker.updateAuth()}, to {@link #updateAuth};
 *   <li>the five {@code List.size()} and four {@code List.get(int)} calls in
 *       {@code NetworkZombieManager.updateAuth(IsoZombie)}, all on
 *       {@code GameServer.udpEngine.connections}, to {@link #size} and {@link #get};
 *   <li>its one {@code IsoZombie.isReanimatedPlayer()} call, to {@link #isReanimatedPlayer}. That
 *       call starts the search for a dead player's corpse, which needs every connection, so the
 *       view is switched off there.
 * </ul>
 *
 * <p>knox-ferric's hook on {@code NetworkZombiePacker.updateAuth()} calls {@link #snapshot}
 * (zombie and player positions), computes in Rust each zombie's candidate connections (a
 * superset of those with a player whose box holds the zombie), and calls {@link #arm}. Then the
 * stock loop runs, and the stock decision code makes every choice. It just walks fewer
 * connections, in the same order. {@link AuthView} has the view itself.
 *
 * <p>Verify mode ({@code arm(.., verify = true)}) checks the claim for every filtered zombie: it
 * asks the stock {@code getRelevantAndDistance} for every alive player of every connection the view
 * left out that the stock loop would have looked at (not the owner, not delayed-disconnecting).
 * A finite answer is a miss.
 */
public final class AuthRedirect {
    private AuthRedirect() {}

    private static Object[] buf = new Object[1024];
    private static Object[] items;
    private static int n;
    private static List<?> conns;
    private static int connCount;
    private static boolean verify;
    private static boolean[] mark = new boolean[64];

    private static int verifyChecked;
    private static int verifyMissed;
    private static int verifyKept;
    private static int verifyBadOrder;

    /** The entries {@link #disarm} writes. */
    public static final int OUT_LEN = 10;

    /**
     * Copies the zombie list and the connections' players for this tick. {@code zxy[2j], zxy[2j+1]}
     * gets zombie {@code j}'s {@code getX(), getY()}. For player {@code k}, {@code pxy[2k], pxy[2k+1]}
     * gets its {@code getX(), getY()}, {@code pinfo[2k]} its connection's index in the list and
     * {@code pinfo[2k+1]} that connection's {@code getRelevantRange()}. {@code need[0..4)} is set to
     * the zombie count, the player count, the connection count and 0. Returns 0, or -1 when
     * {@code SwitchZombiesOwnershipEachUpdate} is on (its round-robin needs every connection, so
     * no filter), or -2 when an array is too small (sizes in {@code need}).
     */
    public static int snapshot(float[] zxy, float[] pxy, int[] pinfo, int[] need) {
        items = null;
        if (ServerOptions.getInstance().switchZombiesOwnershipEachUpdate.getValue()) {
            return -1;
        }
        List<?> cs = GameServer.udpEngine.connections;
        ArrayList<IsoZombie> zl = IsoWorld.instance.currentCell.getZombieList();
        int nz = zl.size();
        int m = cs.size();
        int np = 0;
        for (int j = 0; j < m; j++) {
            for (IsoPlayer p : ((UdpConnection) cs.get(j)).players) {
                if (p != null) {
                    np++;
                }
            }
        }
        need[0] = nz;
        need[1] = np;
        need[2] = m;
        need[3] = 0;
        if (zxy.length < 2 * nz || pxy.length < 2 * np || pinfo.length < 2 * np) {
            return -2;
        }
        if (buf.length < nz) {
            buf = new Object[Integer.highestOneBit(nz) * 2];
        }
        Object[] it = zl.toArray(buf);
        for (int j = 0; j < nz; j++) {
            IsoZombie z = (IsoZombie) it[j];
            zxy[2 * j] = z.getX();
            zxy[2 * j + 1] = z.getY();
        }
        int k = 0;
        for (int j = 0; j < m; j++) {
            UdpConnection c = (UdpConnection) cs.get(j);
            int range = c.getRelevantRange();
            for (IsoPlayer p : c.players) {
                if (p != null && k < np) {
                    pxy[2 * k] = p.getX();
                    pxy[2 * k + 1] = p.getY();
                    pinfo[2 * k] = j;
                    pinfo[2 * k + 1] = range;
                    k++;
                }
            }
        }
        need[1] = k;
        items = it;
        n = nz;
        conns = cs;
        connCount = m;
        return 0;
    }

    /** Arms the view with the last snapshot and Rust's candidates for it. */
    public static void arm(int[] start, int[] cand, boolean probe, boolean verifyOn) {
        verify = verifyOn && !probe;
        verifyChecked = 0;
        verifyMissed = 0;
        verifyKept = 0;
        verifyBadOrder = 0;
        if (mark.length < connCount) {
            mark = new boolean[Integer.highestOneBit(connCount) * 2];
        }
        AuthView.arm(items, n, start, cand, conns, connCount, Thread.currentThread(), probe);
    }

    /** Ends the tick: the view is off for good, {@code out} gets the counters ({@link #OUT_LEN}). */
    public static void disarm(int[] out) {
        AuthView.disarm();
        items = null;
        conns = null;
        if (out != null && out.length >= OUT_LEN) {
            out[0] = AuthView.filtered;
            out[1] = AuthView.passed;
            out[2] = AuthView.resynced;
            out[3] = AuthView.sizeSeen;
            out[4] = AuthView.getSeen;
            out[5] = AuthView.offSeen;
            out[6] = verifyChecked;
            out[7] = verifyMissed;
            out[8] = verifyKept;
            out[9] = verifyBadOrder;
        }
    }

    /** Target of the {@code NetworkZombieManager.updateAuth(IsoZombie)} call in the packer's loop. */
    public static void updateAuth(NetworkZombieManager mgr, IsoZombie z) {
        int j = AuthView.enter(z);
        if (j < 0) {
            mgr.updateAuth(z);
            return;
        }
        try {
            if (verify && AuthView.on) {
                check(z, AuthView.lo, AuthView.hi);
            }
            mgr.updateAuth(z);
        } finally {
            AuthView.leave();
        }
    }

    public static int size(List<?> l) {
        return AuthView.size(l);
    }

    public static Object get(List<?> l, int i) {
        return AuthView.get(l, i);
    }

    public static boolean isReanimatedPlayer(IsoZombie z) {
        AuthView.off();
        return z.isReanimatedPlayer();
    }

    private static void check(IsoZombie z, int lo, int hi) {
        List<?> cs = conns;
        int[] cand = AuthView.cand;
        boolean[] mk = mark;
        for (int k = lo; k < hi; k++) {
            int ci = cand[k];
            if (ci < 0 || ci >= connCount || (k > lo && ci <= cand[k - 1])) {
                verifyBadOrder++;
                continue;
            }
            mk[ci] = true;
        }
        UdpConnection owner = z.getOwner();
        float zx = z.getX();
        float zy = z.getY();
        for (int ci = 0; ci < connCount; ci++) {
            UdpConnection c = (UdpConnection) cs.get(ci);
            boolean kept = mk[ci];
            mk[ci] = false;
            if (c == owner || GameServer.isDelayedDisconnect(c)) {
                continue;
            }
            float r = (float) (c.getRelevantRange() - 2);
            for (IsoPlayer p : c.players) {
                if (p != null && p.isAlive()) {
                    boolean relevant = !Float.isInfinite(p.getRelevantAndDistance(zx, zy, r));
                    if (kept) {
                        if (relevant) {
                            verifyKept++;
                        }
                    } else {
                        verifyChecked++;
                        if (relevant) {
                            verifyMissed++;
                        }
                    }
                }
            }
        }
    }
}
