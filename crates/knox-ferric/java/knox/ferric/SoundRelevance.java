package knox.ferric;

import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.util.ArrayList;
import java.util.IdentityHashMap;
import java.util.Set;
import zombie.gameStates.IngameState;
import zombie.iso.IsoWorld;
import zombie.vehicleNetworkSound.server.Connection;
import zombie.vehicleNetworkSound.server.Manager;
import zombie.vehicles.BaseVehicle;

/**
 * The vehicle sounds each connection should hear, without walking every vehicle for every
 * connection (wall 0j, {@code KNOX_FERRIC_SOUND_FILTER=1}).
 *
 * <p>42.22.2's {@code vehicleNetworkSound.server.Manager.updateConnection} calls
 * {@code getVehiclesRelevantToConnection} for every connection, every tick. That walks every
 * vehicle in the loaded world and asks the package-private {@code Connection.isRelevant}, which
 * takes the largest radius of the vehicle's sounds (alarm 500, backup beeper 150, door alarm 50,
 * engine not idle 200, horn 500, siren 500) and is false whenever that radius is 0. At 500 players
 * the walk was 3.8% of the main thread (JFR, part 4 series 11).
 *
 * <p>ferric redirects the call here. Once per pass this class lists the vehicles that make a
 * sound, in the order {@code IsoCell.getVehicles()} gives them, skipping {@code vehicleId == -1}
 * as stock does. Then for each connection it asks the stock {@code isRelevant} about those only,
 * and adds them to the same set in the same order. A new pass starts when
 * {@code IngameState.numberTicks} changes, or when a connection is served a second time under the
 * same list. Nothing in the pass changes a vehicle's sounds.
 *
 * <p>{@code Connection} is package-private, and the game jar is signed, so this class cannot sit
 * in the game's package: a class in it from another jar is refused ("signer information does not
 * match"; part 4 series 12's first try). It reaches {@code isRelevant} through a private lookup
 * instead. ferric's redirect needs the exact descriptor, so the connection is declared as
 * {@code Connection}: this file is compiled against a public stand-in
 * ({@code java/stubs/zombie/vehicleNetworkSound/server/Connection.java}, never put in the jar), and
 * the game's own class is the one loaded at run time. This class never names a member of it; it
 * only passes the reference on.
 */
public final class SoundRelevance {
    public static final int OUT_LEN = 10;

    static volatile boolean on = "1".equals(System.getenv("KNOX_FERRIC_SOUND_FILTER"));

    public static void setEnabled(boolean enabled) {
        on = enabled;
    }
    static volatile boolean verify = "1".equals(System.getenv("KNOX_FERRIC_SOUND_VERIFY"));

    private static final MethodHandle IS_RELEVANT;
    private static final MethodHandle IS_RELEVANT_4223;
    private static final MethodHandle STOCK_GET_RELEVANT;
    private static final Throwable LOOKUP_FAILED;

    static {
        MethodHandle h = null;
        MethodHandle h4223 = null;
        MethodHandle stockDelegate = null;
        Throwable failed = null;
        try {
            Class<?> c = Class.forName("zombie.vehicleNetworkSound.server.Connection");
            MethodHandles.Lookup connLookup = MethodHandles.privateLookupIn(c, MethodHandles.lookup());
            try {
                // PZ 42.22.2: Connection.isRelevant(BaseVehicle)
                h = connLookup
                        .findVirtual(c, "isRelevant", MethodType.methodType(boolean.class, BaseVehicle.class))
                        .asType(MethodType.methodType(boolean.class, Object.class, BaseVehicle.class));
            } catch (NoSuchMethodException e) {
                // PZ 42.23.0+: TIS added native activeVehicles and changed isRelevant(BaseVehicle, float).
                // Bind Manager.getVehiclesRelevantToConnection directly so ferric redirects delegate cleanly.
                h4223 = connLookup
                        .findVirtual(c, "isRelevant", MethodType.methodType(boolean.class, BaseVehicle.class, float.class))
                        .asType(MethodType.methodType(boolean.class, Object.class, BaseVehicle.class, float.class));
                stockDelegate = MethodHandles.privateLookupIn(Manager.class, MethodHandles.lookup())
                        .findVirtual(Manager.class, "getVehiclesRelevantToConnection",
                                MethodType.methodType(void.class, c, Set.class))
                        .asType(MethodType.methodType(void.class, Object.class, Object.class, Set.class));
            }
        } catch (Throwable t) {
            failed = t;
        }
        IS_RELEVANT = h;
        IS_RELEVANT_4223 = h4223;
        STOCK_GET_RELEVANT = stockDelegate;
        LOOKUP_FAILED = failed;
    }

    private static long tick = Long.MIN_VALUE;
    private static boolean listed;
    private static final ArrayList<BaseVehicle> SOUNDING = new ArrayList<>();
    private static final IdentityHashMap<Object, Boolean> SERVED = new IdentityHashMap<>();
    private static final ArrayList<BaseVehicle> CHECK = new ArrayList<>();
    static long calls, stockCalls, passes, passesBySecondServe, vehiclesWalked, soundingMax, verifyChecked, verifyDiffered;

    private SoundRelevance() {}

    /** Largest sound radius, the same rule as {@code Connection.isRelevant}. */
    static float radius(BaseVehicle v) {
        float r = 0.0f;
        if (v.isAlarmActive()) {
            r = Math.max(r, 500.0f);
        }
        if (v.isBackupBeeperSounding()) {
            r = Math.max(r, 150.0f);
        }
        if (v.isDoorAlarmSounding()) {
            r = Math.max(r, 50.0f);
        }
        if (v.getEngineState() != BaseVehicle.engineStateTypes.Idle) {
            r = Math.max(r, 200.0f);
        }
        if (v.isHornSounding()) {
            r = Math.max(r, 500.0f);
        }
        if (v.isSirenSounding()) {
            r = Math.max(r, 500.0f);
        }
        return r;
    }

    private static boolean relevant(Object c, BaseVehicle v) {
        try {
            return (boolean) IS_RELEVANT.invokeExact((Object) c, v);
        } catch (RuntimeException | Error e) {
            throw e;
        } catch (Throwable t) {
            throw new IllegalStateException(t);
        }
    }

    private static void stock(Object c, Set<BaseVehicle> out) {
        out.clear();
        for (BaseVehicle v : IsoWorld.instance.currentCell.getVehicles()) {
            if (v.vehicleId != -1 && relevant(c, v)) {
                out.add(v);
            }
        }
    }

    /** Replaces {@code getVehiclesRelevantToConnection(c, out)} in {@code Manager.updateConnection}. */
    public static void relevant(Manager m, Connection conn, Set<BaseVehicle> out) {
        relevantObject(m, conn, out);
    }

    /** Public {@code Object}-typed entrypoint for ZombieBuddy (avoids cross-package Connection access). */
    public static void relevantObject(Object m, Object c, Set<BaseVehicle> out) {
        if (IS_RELEVANT == null) {
            if (STOCK_GET_RELEVANT != null && m != null) {
                // PZ 42.23.0+: TIS ships native activeVehicles; delegate directly to stock without overhead.
                calls++;
                stockCalls++;
                try {
                    STOCK_GET_RELEVANT.invokeExact(m, c, out);
                    return;
                } catch (RuntimeException | Error e) {
                    throw e;
                } catch (Throwable t) {
                    throw new IllegalStateException(t);
                }
            }
            // Cannot reach isRelevant: fail the way a missing method would, once per call, loudly.
            throw new IllegalStateException("knox SoundRelevance: no access to Connection.isRelevant", LOOKUP_FAILED);
        }
        calls++;
        if (!on || IsoWorld.instance == null || IsoWorld.instance.currentCell == null) {
            stockCalls++;
            stock(c, out);
            return;
        }
        long t = IngameState.instance != null ? IngameState.instance.numberTicks : Long.MIN_VALUE;
        boolean again = SERVED.containsKey(c);
        if (!listed || t != tick || again) {
            if (listed && t == tick && again) {
                passesBySecondServe++;
            }
            SOUNDING.clear();
            SERVED.clear();
            for (BaseVehicle v : IsoWorld.instance.currentCell.getVehicles()) {
                vehiclesWalked++;
                if (v.vehicleId != -1 && radius(v) > 0.0f) {
                    SOUNDING.add(v);
                }
            }
            soundingMax = Math.max(soundingMax, SOUNDING.size());
            tick = t;
            listed = true;
            passes++;
        }
        SERVED.put(c, Boolean.TRUE);
        out.clear();
        for (int i = 0; i < SOUNDING.size(); i++) {
            BaseVehicle v = SOUNDING.get(i);
            if (relevant(c, v)) {
                out.add(v);
            }
        }
        if (verify) {
            verifyChecked++;
            CHECK.clear();
            for (BaseVehicle v : IsoWorld.instance.currentCell.getVehicles()) {
                if (v.vehicleId != -1 && relevant(c, v)) {
                    CHECK.add(v);
                }
            }
            // Same members, added in the same relative order by construction, so the set iterates alike.
            if (out.size() != CHECK.size() || !out.containsAll(CHECK)) {
                verifyDiffered++;
            }
        }
    }

    /** True when the private lookup worked on either 42.22.2 or 42.23.0+ (the check reads this). */
    public static boolean reachable() {
        return IS_RELEVANT != null || (IS_RELEVANT_4223 != null && STOCK_GET_RELEVANT != null);
    }

    /** True only on builds (42.22.2) that still need Knox's sounding-vehicle filter (42.23.0+ has native activeVehicles). */
    public static boolean needsFilter() {
        return IS_RELEVANT != null;
    }

    /**
     * on, verify, calls, stock-path calls, passes, passes started by a second serve in one tick,
     * vehicles walked, most sounding vehicles in a pass, verify checks and differences.
     */
    public static void stats(int[] out) {
        long[] v = {on ? 1 : 0, verify ? 1 : 0, calls, stockCalls, passes, passesBySecondServe, vehiclesWalked, soundingMax, verifyChecked,
            verifyDiffered};
        for (int i = 0; i < OUT_LEN && i < out.length; i++) {
            out[i] = (int) Math.min(Integer.MAX_VALUE, v[i]);
        }
    }
}
