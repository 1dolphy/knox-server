import knox.ferric.TickGate;
import zombie.core.utils.UpdateLimit;

/**
 * Checks knox.ferric.TickGate against the game's own UpdateLimit. Needs the game jar on the class
 * path. Exit 0 on success.
 *
 * <ul>
 *   <li>Only the first limiter with the stock 100 ms delay gets the armed period, and only after
 *       adjust's redirect was seen; the 1000 and 2000 ms limiters, and a later 100 ms one, keep
 *       theirs.
 *   <li>Over one real second the armed tick limiter (20 Hz) passes about 20 checks; the control,
 *       a stock 100 ms limiter polled the same way, about 10.
 *   <li>A chance scaled with TickGate.scale and fed to the server's AdjustForFramerate formula
 *       ((int) (m * 0.33333334f) ticks per event) gives the 10 Hz events per second at 15, 20, 30
 *       and 60 Hz. Control: the unscaled n at 20 Hz gives about twice as many.
 * </ul>
 *
 *   javac -cp <game jar> -d <out> java/knox/ferric/TickGate.java
 *   java -cp <out>:<game jar> java/check/TickGateCheck.java
 */
public final class TickGateCheck {
    static int failures = 0;

    static void expect(boolean ok, String what) {
        if (!ok) {
            failures++;
            System.out.println("FAIL " + what);
        }
    }

    /** The server's AdjustForFramerate (42.22.2, RandInterface): ticks per 1-in-m event. */
    static int serverAdjust(int n) {
        return (int) (n * 0.33333334f);
    }

    /** Events per second for a 1-in-serverAdjust(m) chance per tick at `rate` Hz. */
    static double perSecond(int m, int rate) {
        int k = serverAdjust(m);
        return k <= 0 ? Double.POSITIVE_INFINITY : rate / (double) k;
    }

    static int passes(UpdateLimit u, long ms, boolean viaGate) throws InterruptedException {
        long end = System.nanoTime() + ms * 1_000_000L;
        int n = 0;
        while (System.nanoTime() < end) {
            if (viaGate ? TickGate.check(u) : u.Check()) {
                n++;
            }
            Thread.sleep(1);
        }
        return n;
    }

    public static void main(String[] args) throws Exception {
        UpdateLimit slow = new UpdateLimit(2000L);
        UpdateLimit world = new UpdateLimit(1000L);
        UpdateLimit tick = new UpdateLimit(100L);
        UpdateLimit later = new UpdateLimit(100L);

        // Not armed: nothing changes.
        TickGate.check(tick);
        expect(tick.getDelay() == 100L, "not armed but the tick limiter changed");

        TickGate.arm(20);
        // Armed, but adjust's redirect not seen yet: the tick limiter keeps the stock period.
        TickGate.check(tick);
        expect(tick.getDelay() == 100L, "period changed before adjust was seen");
        TickGate.testAdjustSeen();
        TickGate.check(slow);
        TickGate.check(world);
        TickGate.check(tick);
        TickGate.check(later);
        expect(slow.getDelay() == 2000L && world.getDelay() == 1000L, "a non-tick limiter changed");
        expect(tick.getDelay() == 50L, "tick limiter delay " + tick.getDelay() + ", not 50");
        expect(later.getDelay() == 100L, "a second 100 ms limiter changed");
        int[] s = new int[TickGate.OUT_LEN];
        TickGate.stats(s);
        expect(s[0] == 2 && s[1] == 3 && s[2] == 1 && s[5] == 50, "counters " + java.util.Arrays.toString(s));

        // One real second: about 20 passes armed, about 10 for the stock control.
        UpdateLimit control = new UpdateLimit(100L);
        tick.Reset();
        int armed = passes(tick, 1000, true);
        int stock = passes(control, 1000, false);
        expect(armed >= 18 && armed <= 22, "armed 20 Hz limiter passed " + armed + " times in 1 s");
        expect(stock >= 9 && stock <= 11, "control 10 Hz limiter passed " + stock + " times in 1 s");

        // Events per second kept across rates (scaling), within the formula's rounding.
        double worst = 0;
        for (int rate : new int[] {15, 20, 30, 60}) {
            for (int n = 30; n <= 30_000; n += 7) {
                double want = perSecond(n, 10);
                double got = perSecond(TickGate.scale(n, rate), rate);
                double rel = Math.abs(got - want) / want;
                // The truncation to whole ticks moves either side by under one tick in k.
                double allowed = 2.0 / serverAdjust(n);
                worst = Math.max(worst, rel / allowed);
                expect(rel <= allowed, "rate " + rate + " n " + n + ": " + got + " events/s vs " + want);
            }
        }
        // Control: no scaling at 20 Hz doubles the rate.
        int controlBad = 0;
        for (int n = 30; n <= 30_000; n += 7) {
            double rel = Math.abs(perSecond(n, 20) - perSecond(n, 10)) / perSecond(n, 10);
            if (rel > 2.0 / serverAdjust(n)) {
                controlBad++;
            }
        }
        expect(controlBad > 4000, "control: unscaled chances off at only " + controlBad + " values");
        expect(TickGate.scale(30, 10) == 30 && TickGate.scale(0, 20) == 0 && TickGate.scale(-5, 20) == -5
                && TickGate.scale(Integer.MAX_VALUE, 60) == Integer.MAX_VALUE && TickGate.scale(1, 15) == 2,
            "scale edge cases");

        if (failures > 0) {
            System.out.println("TickGateCheck: " + failures + " failures");
            System.exit(1);
        }
        System.out.printf("TickGateCheck: ok (20 Hz limiter %d passes in 1 s, stock control %d; events/s kept at 15-60 Hz,"
                + " worst %.0f%% of the rounding allowance; control unscaled off at %d values)%n",
            armed, stock, worst * 100, controlBad);
    }
}
