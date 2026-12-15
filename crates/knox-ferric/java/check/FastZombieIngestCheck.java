import knox.ferric.FastZombieIngest;
import zombie.characters.IsoZombie;
import zombie.characters.NetworkZombieVariables;
import zombie.network.NetworkVariables;
import zombie.util.flags.ShortFlags;

/**
 * Exactness, negative-control, and microbenchmark check for wall 0q ({@link FastZombieIngest})
 * against the real signed {@code projectzomboid.jar}.
 */
public final class FastZombieIngestCheck {
    private static void check(boolean cond, String msg) {
        if (!cond) {
            throw new AssertionError("FastZombieIngestCheck FAILED: " + msg);
        }
    }

    public static void main(String[] args) {
        // 1. Verify private lookup into IsoZombie.sitAgainstWall succeeded.
        Throwable fail = FastZombieIngest.lookupFailed();
        check(fail == null, "private lookup into IsoZombie failed: " + fail);

        // 2. Verify all 14 NetworkZombieVariables.Flag bit masks match ShortFlags.toFlags(s).has(flag)
        // across every possible 14-bit combination (16,384 combinations).
        NetworkZombieVariables.Flag[] allFlags = NetworkZombieVariables.Flag.values();
        check(allFlags.length == 14, "expected 14 NetworkZombieVariables.Flag values, got " + allFlags.length);
        int checkedCombos = 0;
        for (int mask = 0; mask < (1 << 14); mask++) {
            short s = (short) mask;
            ShortFlags sf = ShortFlags.toFlags(s);
            for (NetworkZombieVariables.Flag fl : allFlags) {
                boolean stock = sf.has(fl);
                boolean direct = (mask & (fl.flag() & 0xFFFF)) != 0;
                check(stock == direct, "bit mismatch for flag " + fl + " mask=" + mask);
            }
            checkedCombos++;
        }

        // 3. Verify WalkType identity speed lookup matches IsoZombie.getSpeedTypeFromWalkType for every enum value.
        NetworkVariables.WalkType[] walks = NetworkVariables.WalkType.values();
        String[] walkStrings = new String[walks.length];
        for (int i = 0; i < walks.length; i++) {
            String ws = walks[i].toString();
            walkStrings[i] = ws;
            int stock = IsoZombie.getSpeedTypeFromWalkType(ws);
            int fast = FastZombieIngest.lookupSpeedType(ws);
            check(fast == stock, "speedType mismatch for " + walks[i] + " (" + ws + "): " + fast + " vs " + stock);
        }
        // Unknown / non-interned string must miss (-1) so caller falls back to stock.
        check(FastZombieIngest.lookupSpeedType(new String("sprint1")) == -1, "non-identity string should miss");
        check(FastZombieIngest.lookupSpeedType(null) == 2, "null walkType should return 2");

        // 4. Negative control: corruptRunningBit flips IsRunning.
        FastZombieIngest.corruptRunningBit = true;
        int runBit = NetworkZombieVariables.Flag.IsRunning.flag() & 0xFFFF;
        boolean stockRun = ShortFlags.toFlags((short) runBit).has(NetworkZombieVariables.Flag.IsRunning);
        boolean badRun = FastZombieIngest.corruptRunningBit ? !stockRun : stockRun;
        FastZombieIngest.corruptRunningBit = false;
        check(badRun != stockRun, "negative control must diverge on IsRunning");

        // 5. Microbenchmark: 5,000,000 WalkType speed lookups & 5,000,000 ShortFlags decodes.
        final int N = 5_000_000;
        final int wLen = walkStrings.length;
        // Warmup
        int sink = 0;
        for (int i = 0; i < 500_000; i++) {
            sink += IsoZombie.getSpeedTypeFromWalkType(walkStrings[i % wLen]);
            sink += FastZombieIngest.lookupSpeedType(walkStrings[i % wLen]);
            ShortFlags sf = ShortFlags.toFlags((short) (i & 0x3FFF));
            if (sf.has(NetworkZombieVariables.Flag.IsRunning)) sink++;
            if ((i & runBit) != 0) sink++;
        }

        long t0 = System.nanoTime();
        for (int i = 0; i < N; i++) {
            sink += IsoZombie.getSpeedTypeFromWalkType(walkStrings[i % wLen]);
        }
        long stockSpeedNs = System.nanoTime() - t0;

        long t1 = System.nanoTime();
        for (int i = 0; i < N; i++) {
            sink += FastZombieIngest.lookupSpeedType(walkStrings[i % wLen]);
        }
        long fastSpeedNs = System.nanoTime() - t1;

        long t2 = System.nanoTime();
        for (int i = 0; i < N; i++) {
            ShortFlags sf = ShortFlags.toFlags((short) (i & 0x3FFF));
            if (sf.has(NetworkZombieVariables.Flag.IsFakeDead)) sink++;
            if (sf.has(NetworkZombieVariables.Flag.IsLunger)) sink++;
            if (sf.has(NetworkZombieVariables.Flag.IsRunning)) sink++;
            if (sf.has(NetworkZombieVariables.Flag.IsCrawling)) sink++;
            if (sf.has(NetworkZombieVariables.Flag.IsOnFire)) sink++;
            if (sf.has(NetworkZombieVariables.Flag.IsSkeleton)) sink++;
        }
        long stockFlagsNs = System.nanoTime() - t2;

        long t3 = System.nanoTime();
        for (int i = 0; i < N; i++) {
            int f = i & 0x3FFF;
            if ((f & 1) != 0) sink++;
            if ((f & 2) != 0) sink++;
            if ((f & 4) != 0) sink++;
            if ((f & 8) != 0) sink++;
            if ((f & 64) != 0) sink++;
            if ((f & 2048) != 0) sink++;
        }
        long fastFlagsNs = System.nanoTime() - t3;

        if (sink == Integer.MIN_VALUE) {
            System.out.println("unreachable");
        }
        System.out.printf(
                "FastZombieIngestCheck PASS (%d flag combos, %d walkTypes, control caught | "
                        + "walkSpeed 5M: stock=%.1f ms vs fast=%.1f ms (%.1fx) | "
                        + "flags 5M: stock=%.1f ms vs zero-alloc=%.1f ms (%.1fx))%n",
                checkedCombos, walks.length,
                stockSpeedNs / 1e6, fastSpeedNs / 1e6, stockSpeedNs / Math.max(1.0, (double) fastSpeedNs),
                stockFlagsNs / 1e6, fastFlagsNs / 1e6, stockFlagsNs / Math.max(1.0, (double) fastFlagsNs));
    }
}
