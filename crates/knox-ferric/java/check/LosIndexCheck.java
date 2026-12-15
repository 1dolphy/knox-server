import java.util.ArrayList;
import java.util.Random;
import knox.ferric.LosIndex;

/**
 * Checks knox.ferric.LosIndex (wall 0m). Needs the game jar on the class path. Exit 0 on success.
 *
 * <ul>
 *   <li>The private lookups into ServerLOS and its package-private PlayerData resolve against the
 *       game's own classes (playersMain, player, px, py, pz, visible).
 *   <li>Same answers as findData's walk: a list of records, one per player, churned the way
 *       addPlayer and removePlayer do (append a new player's record; remove any record), with
 *       2,000,000 asks for players present and absent in game-shaped runs (one player asked many
 *       times in a row, as IsoPlayer.updateLOS does). Every answer must be the walk's.
 *   <li>Control: trusting a remembered position without looking must give wrong answers.
 * </ul>
 */
public class LosIndexCheck {
    record Rec(Object player) {}

    static Object walk(ArrayList<Rec> l, Object p) {
        for (Rec r : l) {
            if (r.player == p) {
                return r;
            }
        }
        return null;
    }

    static long run(long seed, int asks) throws Throwable {
        Random rnd = new Random(seed);
        ArrayList<Rec> list = new ArrayList<>();
        ArrayList<Object> players = new ArrayList<>();
        for (int i = 0; i < 300; i++) {
            Object p = new Object();
            players.add(p);
            list.add(new Rec(p));
        }
        LosIndex.PlayerOf of = r -> ((Rec) r).player;
        long wrong = 0;
        Object who = players.get(0);
        for (int k = 0; k < asks; k++) {
            int c = rnd.nextInt(1000);
            if (c == 0 && !list.isEmpty()) {
                Rec gone = list.remove(rnd.nextInt(list.size())); // removePlayer
                if (rnd.nextBoolean()) {
                    list.add(new Rec(gone.player)); // the same player joins again: a new record at the end
                }
            } else if (c == 1) {
                Object p = new Object(); // addPlayer for a new player
                players.add(p);
                list.add(new Rec(p));
            }
            if (rnd.nextInt(40) == 0) {
                // The next player's updateLOS: a player in the world, now and then one who has left.
                who = rnd.nextInt(10) == 0 || list.isEmpty() ? players.get(rnd.nextInt(players.size())) : list.get(rnd.nextInt(list.size())).player;
            }
            if (LosIndex.find(list, who, of) != walk(list, who)) {
                wrong++;
            }
        }
        return wrong;
    }

    public static void main(String[] args) throws Throwable {
        int failures = 0;
        Throwable lf = LosIndex.lookupFailed();
        if (lf != null) {
            System.out.println("FAIL: private lookups did not resolve: " + lf);
            failures++;
        }
        LosIndex.testReset(true, false);
        long wrong = run(11, 2_000_000);
        int[] s = new int[LosIndex.OUT_LEN];
        LosIndex.stats(s);
        if (wrong != 0) {
            System.out.println("FAIL: " + wrong + " answers differed from the walk");
            failures++;
        }
        if (!(s[5] > 1_500_000 && s[6] > 0 && s[7] > 0)) {
            System.out.println("FAIL: stats " + java.util.Arrays.toString(s));
            failures++;
        }
        LosIndex.testReset(true, false);
        LosIndex.trustStale = true;
        long control = run(11, 2_000_000);
        LosIndex.trustStale = false;
        if (control < 100) {
            System.out.println("FAIL: control: trusting stale positions gave only " + control + " wrong answers");
            failures++;
        }
        if (failures > 0) {
            System.out.println("LosIndexCheck: FAILED (" + failures + ")");
            System.exit(1);
        }
        System.out.printf("LosIndexCheck: OK (lookups into ServerLOS$PlayerData resolved; 2000000 asks with churn, 0 differed: %d at the remembered position, %d walked, %d absent; control: %d wrong caught)%n",
                s[5], s[6], s[7], control);
    }
}
