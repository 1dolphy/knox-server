package knox.ferric;

import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import zombie.characters.IsoZombie;
import zombie.characters.NetworkZombieVariables;
import zombie.network.GameClient;
import zombie.network.NetworkVariables;

/**
 * Zero-allocation, state-guarded {@code NetworkZombieVariables.setBooleanVariables} and
 * identity-cached {@code IsoZombie.setSpeedTypeFromWalkType} inside
 * {@code NetworkZombiePacker.applyZombie} (wall 0q, {@code KNOX_FERRIC_FAST_ZOMBIE_INGEST=1}).
 *
 * <p>At 500 players in town, {@code ZombieSimulationPacket.parse} -> {@code parseZombie} ->
 * {@code applyZombie} runs ~250,000 times/second (7.6M times in 30 s, 7.5% of the entire main
 * thread before 0i, ~4.3% remaining after 0i). Every single call in stock 42.22.2:
 * <ul>
 *   <li>Allocates {@code new ShortFlags(short)} via {@code ShortFlags.toFlags(short)} and runs
 *       14 {@code ShortFlags.has(ShortFlag)} interface dispatches.</li>
 *   <li>Calls {@code setSitAgainstWall(boolean)}, which invokes {@code NetworkZombieAI.extraUpdate()}
 *       -> {@code NetworkZombieSimulator.getInstance().addExtraUpdate(z)} on every tick even on a
 *       dedicated server where {@code z.getOwner() != null} makes {@code addExtraUpdate} a no-op.</li>
 *   <li>Calls {@code StopBurning()}, {@code setFakeDead(false)}, {@code setSkeleton(false)}, and
 *       {@code setAnimRecorderActive(false, true)} even when those states are already false.</li>
 *   <li>Calls {@code IsoZombie.getSpeedTypeFromWalkType(String)} (whitespace scan + {@code startsWith}
 *       checks) even though {@code applyZombie} just assigned {@code packet.walkType.toString()} from
 *       a fixed 12-value enum.</li>
 * </ul>
 *
 * <p>Wall 0q decodes the exact runtime {@code NetworkZombieVariables.Flag.flag()} bit masks with
 * zero heap allocations, guards expensive setters against current zombie state, and maps
 * {@code NetworkVariables.WalkType.toString()} by reference identity in O(1).
 */
public final class FastZombieIngest {
    /** {@link #stats} length. */
    public static final int OUT_LEN = 10;

    static volatile boolean on = "1".equals(System.getenv("KNOX_FERRIC_FAST_ZOMBIE_INGEST"));

    public static void setEnabled(boolean enabled) {
        on = enabled;
    }
    static volatile boolean verify = "1".equals(System.getenv("KNOX_FERRIC_FAST_ZOMBIE_INGEST_VERIFY"));
    /** Negative control for {@code FastZombieIngestCheck}: invert {@code IsRunning} bit. */
    public static volatile boolean corruptRunningBit = false;

    // Exact bit masks loaded directly from 42.22.2's enum ordinals at class init.
    static final int BIT_FAKE_DEAD = NetworkZombieVariables.Flag.IsFakeDead.flag() & 0xFFFF;
    static final int BIT_LUNGER = NetworkZombieVariables.Flag.IsLunger.flag() & 0xFFFF;
    static final int BIT_RUNNING = NetworkZombieVariables.Flag.IsRunning.flag() & 0xFFFF;
    static final int BIT_CRAWLING = NetworkZombieVariables.Flag.IsCrawling.flag() & 0xFFFF;
    static final int BIT_SIT_AGAINST_WALL = NetworkZombieVariables.Flag.IsSitAgainstWall.flag() & 0xFFFF;
    static final int BIT_REANIMATED_PLAYER = NetworkZombieVariables.Flag.IsReanimatedPlayer.flag() & 0xFFFF;
    static final int BIT_ON_FIRE = NetworkZombieVariables.Flag.IsOnFire.flag() & 0xFFFF;
    static final int BIT_USELESS = NetworkZombieVariables.Flag.IsUseless.flag() & 0xFFFF;
    static final int BIT_ON_FLOOR = NetworkZombieVariables.Flag.IsOnFloor.flag() & 0xFFFF;
    static final int BIT_REANIMATED_GRAPPLE = NetworkZombieVariables.Flag.IsReanimatedForGrappleOnly.flag() & 0xFFFF;
    static final int BIT_CAN_WALK = NetworkZombieVariables.Flag.IsCanWalk.flag() & 0xFFFF;
    static final int BIT_SKELETON = NetworkZombieVariables.Flag.IsSkeleton.flag() & 0xFFFF;
    static final int BIT_FALL_ON_FRONT = NetworkZombieVariables.Flag.IsFallOnFront.flag() & 0xFFFF;
    static final int BIT_ANIM_REC = NetworkZombieVariables.Flag.IsAnimationRecording.flag() & 0xFFFF;

    // Precomputed walkType.toString() -> speedType identity table.
    private static final String[] WALK_STRINGS;
    private static final int[] WALK_SPEEDS;

    // Private setter for IsoZombie.sitAgainstWall (bypasses client-only extraUpdate() on server).
    private static final MethodHandle MH_SET_SIT_FIELD;
    private static final Throwable LOOKUP_FAILED;

    static {
        NetworkVariables.WalkType[] wt = NetworkVariables.WalkType.values();
        WALK_STRINGS = new String[wt.length];
        WALK_SPEEDS = new int[wt.length];
        for (int i = 0; i < wt.length; i++) {
            String s = wt[i].toString();
            WALK_STRINGS[i] = s;
            WALK_SPEEDS[i] = IsoZombie.getSpeedTypeFromWalkType(s);
        }

        MethodHandle setSit = null;
        Throwable fail = null;
        try {
            MethodHandles.Lookup lk = MethodHandles.privateLookupIn(IsoZombie.class, MethodHandles.lookup());
            setSit = lk.findSetter(IsoZombie.class, "sitAgainstWall", boolean.class)
                    .asType(MethodType.methodType(void.class, IsoZombie.class, boolean.class));
        } catch (Throwable t) {
            fail = t;
        }
        MH_SET_SIT_FIELD = setSit;
        LOOKUP_FAILED = fail;
    }

    /** Whether private field lookup resolved cleanly. */
    public static Throwable lookupFailed() {
        return LOOKUP_FAILED;
    }

    static long flagCalls, flagFastPath, flagStockPath, sitBypassed, speedCalls, speedHits, speedMisses;
    static long verifyChecked, verifyDiffered;

    private FastZombieIngest() {}

    /**
     * Redirect target for {@code NetworkZombieVariables.setBooleanVariables(IsoZombie, short)V}
     * inside {@code NetworkZombiePacker.applyZombie(IsoZombie)V}.
     */
    public static void setBooleanVariables(IsoZombie z, short rawFlags) {
        flagCalls++;
        if (!on || z == null) {
            flagStockPath++;
            NetworkZombieVariables.setBooleanVariables(z, rawFlags);
            return;
        }
        flagFastPath++;
        final int f = rawFlags & 0xFFFF;

        final boolean wantFakeDead = (f & BIT_FAKE_DEAD) != 0;
        if (wantFakeDead || z.isFakeDead()) {
            z.setFakeDead(wantFakeDead);
        }

        z.lunger = (f & BIT_LUNGER) != 0;
        final boolean wantRunning = (f & BIT_RUNNING) != 0;
        z.running = corruptRunningBit ? !wantRunning : wantRunning;
        z.crawling = (f & BIT_CRAWLING) != 0;

        final boolean wantSit = (f & BIT_SIT_AGAINST_WALL) != 0;
        if (!GameClient.client && MH_SET_SIT_FIELD != null && z.getOwner() != null) {
            // On a dedicated server with non-null owner, NetworkZombieAI.extraUpdate() is a strict no-op.
            if (z.isSitAgainstWall() != wantSit) {
                try {
                    MH_SET_SIT_FIELD.invokeExact(z, wantSit);
                } catch (Throwable t) {
                    z.setSitAgainstWall(wantSit);
                }
            }
            sitBypassed++;
        } else {
            z.setSitAgainstWall(wantSit);
        }

        final boolean wantReanim = (f & BIT_REANIMATED_PLAYER) != 0;
        z.setReanimatedPlayer(wantReanim);

        final boolean wantFire = (f & BIT_ON_FIRE) != 0;
        if (wantFire) {
            z.SetOnFire();
        } else if (z.isOnFire()) {
            z.StopBurning();
        }

        z.setUseless((f & BIT_USELESS) != 0);

        if (wantReanim) {
            z.setOnFloor((f & BIT_ON_FLOOR) != 0);
        }

        z.setReanimatedForGrappleOnly((f & BIT_REANIMATED_GRAPPLE) != 0);
        z.setCanWalk((f & BIT_CAN_WALK) != 0);

        final boolean wantSkeleton = (f & BIT_SKELETON) != 0;
        if (wantSkeleton || z.isSkeleton()) {
            z.setSkeleton(wantSkeleton);
        }

        z.setFallOnFront((f & BIT_FALL_ON_FRONT) != 0);

        final boolean wantRec = (f & BIT_ANIM_REC) != 0;
        if (wantRec || z.isAnimationRecorderActive()) {
            z.setAnimRecorderActive(wantRec, true);
        }

        if (verify) {
            verifyFlags(z, rawFlags);
        }
    }

    /**
     * Redirect target for {@code IsoZombie.setSpeedTypeFromWalkType()V} inside
     * {@code NetworkZombiePacker.applyZombie(IsoZombie)V}.
     */
    public static void setSpeedTypeFromWalkType(IsoZombie z) {
        speedCalls++;
        if (!on || z == null) {
            if (z != null) {
                z.setSpeedTypeFromWalkType();
            }
            return;
        }
        String wt = z.getWalkType();
        int speed = lookupSpeedType(wt);
        if (speed >= 0) {
            speedHits++;
            z.speedType = speed;
        } else {
            speedMisses++;
            z.setSpeedTypeFromWalkType();
        }
        if (verify) {
            verifyChecked++;
            int expected = IsoZombie.getSpeedTypeFromWalkType(wt);
            if (z.speedType != expected) {
                verifyDiffered++;
            }
        }
    }

    /** O(1) identity lookup against the 12 {@code NetworkVariables.WalkType.toString()} constants. */
    public static int lookupSpeedType(String wt) {
        if (wt == null) {
            return 2;
        }
        String[] keys = WALK_STRINGS;
        for (int i = 0; i < keys.length; i++) {
            if (keys[i] == wt) {
                return WALK_SPEEDS[i];
            }
        }
        return -1;
    }

    /** Verifies every decoded boolean field on {@code z} against {@code rawFlags}. */
    private static void verifyFlags(IsoZombie z, short rawFlags) {
        verifyChecked++;
        int f = rawFlags & 0xFFFF;
        boolean ok = z.lunger == ((f & BIT_LUNGER) != 0)
                && z.running == ((f & BIT_RUNNING) != 0)
                && z.crawling == ((f & BIT_CRAWLING) != 0)
                && z.isSitAgainstWall() == ((f & BIT_SIT_AGAINST_WALL) != 0)
                && z.isReanimatedPlayer() == ((f & BIT_REANIMATED_PLAYER) != 0)
                && z.isUseless() == ((f & BIT_USELESS) != 0)
                && z.isCanWalk() == ((f & BIT_CAN_WALK) != 0)
                && z.isSkeleton() == ((f & BIT_SKELETON) != 0)
                && z.isFallOnFront() == ((f & BIT_FALL_ON_FRONT) != 0);
        if (!ok) {
            verifyDiffered++;
        }
    }

    /**
     * Stats: on, verify, flagCalls, flagFastPath, sitBypassed, speedCalls, speedHits,
     * speedMisses, verifyChecked, verifyDiffered.
     */
    public static void stats(int[] out) {
        long[] v = new long[] {
            on ? 1 : 0,
            verify ? 1 : 0,
            flagCalls,
            flagFastPath,
            sitBypassed,
            speedCalls,
            speedHits,
            speedMisses,
            verifyChecked,
            verifyDiffered
        };
        for (int i = 0; i < OUT_LEN && i < out.length; i++) {
            out[i] = (int) Math.min(Integer.MAX_VALUE, v[i]);
        }
    }

    /** For {@code FastZombieIngestCheck}: configure without env vars and reset counters. */
    public static void testSet(boolean onVal, boolean verifyVal) {
        on = onVal;
        verify = verifyVal;
        corruptRunningBit = false;
        flagCalls = flagFastPath = flagStockPath = sitBypassed = 0;
        speedCalls = speedHits = speedMisses = 0;
        verifyChecked = verifyDiffered = 0;
    }
}
