package knox.ferric;

import java.util.ArrayList;
import java.util.HashMap;
import java.util.Set;
import zombie.characters.IsoPlayer;
import zombie.gameStates.IngameState;
import zombie.iso.IsoWorld;
import zombie.vehicles.BaseVehicle;

/**
 * {@code checkIsNearVehicle} without walking every vehicle for every player (wall 0k,
 * {@code KNOX_FERRIC_NEAR_VEHICLE=1}).
 *
 * <p>42.22.2's {@code IsoGameCharacter.checkIsNearVehicle} (called twice from
 * {@code IsoPlayer.updateInternal2}) walks every vehicle in the loaded world. It returns true at
 * the first one with {@code DistTo(player) < 3.5}, first calling {@code setNearWallCrouching(true)}
 * if the player is sneaking. At 500 players this was 1.9% of the main thread (JFR, part 4 series
 * 11). {@code DistTo} is {@code |dx| + |dy|}, so a vehicle it accepts is less than 3.5 tiles away
 * on each axis. Which vehicle is found first does not matter: the result and the side effect are
 * the same for any of them.
 *
 * <p>Once per tick ({@code IngameState.numberTicks}), and whenever the vehicle set's size changes,
 * the vehicles are put in a grid of 16-tile cells by their position. A call looks only at cells
 * within 3.5 plus {@link #slack} tiles of the player, and asks the stock {@code DistTo} about
 * each vehicle there. The player's own position is read live. This is exact as long as no vehicle
 * moves more than the slack (8 tiles by default) between the grid's build and the call. The verify
 * mode ({@code KNOX_FERRIC_NEAR_VEHICLE_VERIFY=1}) counts every call where it would not have been.
 */
public final class NearVehicle {
    public static final int OUT_LEN = 9;
    static final float NEAR = 3.5f;
    static final int CELL = 16;

    static volatile boolean on = "1".equals(System.getenv("KNOX_FERRIC_NEAR_VEHICLE"));

    public static void setEnabled(boolean enabled) {
        on = enabled;
    }
    static volatile boolean verify = "1".equals(System.getenv("KNOX_FERRIC_NEAR_VEHICLE_VERIFY"));
    static float slack = parse(System.getenv("KNOX_FERRIC_NEAR_VEHICLE_SLACK"), 8.0f);

    private static Thread owner;
    private static long tick = Long.MIN_VALUE;
    private static int builtSize = -1;
    private static final HashMap<Long, ArrayList<BaseVehicle>> GRID = new HashMap<>();
    private static final ArrayList<ArrayList<BaseVehicle>> SPARE = new ArrayList<>();
    static long calls, stockPath, builds, candidates, found, verifyChecked, verifyDiffered;

    private NearVehicle() {}

    static float parse(String s, float d) {
        try {
            return s == null ? d : Math.max(0.0f, Float.parseFloat(s));
        } catch (NumberFormatException e) {
            return d;
        }
    }

    static long key(int cx, int cy) {
        return ((long) cx << 32) ^ (cy & 0xffffffffL);
    }

    private static void build(Set<BaseVehicle> vehicles) {
        for (ArrayList<BaseVehicle> l : GRID.values()) {
            l.clear();
            SPARE.add(l);
        }
        GRID.clear();
        for (BaseVehicle v : vehicles) {
            long k = key(Math.floorDiv((int) Math.floor(v.getX()), CELL), Math.floorDiv((int) Math.floor(v.getY()), CELL));
            ArrayList<BaseVehicle> l = GRID.get(k);
            if (l == null) {
                l = SPARE.isEmpty() ? new ArrayList<>() : SPARE.remove(SPARE.size() - 1);
                GRID.put(k, l);
            }
            l.add(v);
        }
        builtSize = vehicles.size();
        builds++;
    }

    /** The stock answer, without the side effect. */
    private static boolean stockNear(IsoPlayer p, Set<BaseVehicle> vehicles) {
        for (BaseVehicle v : vehicles) {
            if (v.DistTo(p) < NEAR) {
                return true;
            }
        }
        return false;
    }

    /** Replaces {@code checkIsNearVehicle()} in {@code IsoPlayer.updateInternal2}. */
    public static boolean check(IsoPlayer p) {
        Thread t = Thread.currentThread();
        if (owner == null) {
            owner = t;
        }
        if (!on || t != owner || IsoWorld.instance == null || IsoWorld.instance.currentCell == null) {
            if (t == owner) {
                stockPath++;
            }
            return p.checkIsNearVehicle();
        }
        calls++;
        Set<BaseVehicle> vehicles = IsoWorld.instance.currentCell.getVehicles();
        long now = IngameState.instance != null ? IngameState.instance.numberTicks : Long.MIN_VALUE;
        if (now != tick || vehicles.size() != builtSize) {
            build(vehicles);
            tick = now;
        }
        float px = p.getX(), py = p.getY(), r = NEAR + slack;
        int x0 = Math.floorDiv((int) Math.floor(px - r), CELL), x1 = Math.floorDiv((int) Math.floor(px + r), CELL);
        int y0 = Math.floorDiv((int) Math.floor(py - r), CELL), y1 = Math.floorDiv((int) Math.floor(py + r), CELL);
        boolean near = false;
        search:
        for (int cx = x0; cx <= x1; cx++) {
            for (int cy = y0; cy <= y1; cy++) {
                ArrayList<BaseVehicle> l = GRID.get(key(cx, cy));
                if (l == null) {
                    continue;
                }
                for (int i = 0; i < l.size(); i++) {
                    candidates++;
                    if (l.get(i).DistTo(p) < NEAR) {
                        near = true;
                        break search;
                    }
                }
            }
        }
        if (verify) {
            verifyChecked++;
            if (near != stockNear(p, vehicles)) {
                verifyDiffered++;
            }
        }
        if (near) {
            found++;
            if (p.isSneaking()) {
                p.setNearWallCrouching(true);
            }
        }
        return near;
    }

    /** on, verify, calls, stock-path calls, grid builds, vehicles asked, near, verify checks, differences. */
    public static void stats(int[] out) {
        long[] v = {on ? 1 : 0, verify ? 1 : 0, calls, stockPath, builds, candidates, found, verifyChecked, verifyDiffered};
        for (int i = 0; i < OUT_LEN && i < out.length; i++) {
            out[i] = (int) Math.min(Integer.MAX_VALUE, v[i]);
        }
    }
}
