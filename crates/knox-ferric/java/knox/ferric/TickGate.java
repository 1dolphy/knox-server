package knox.ferric;

import zombie.GameTime;
import zombie.core.random.RandStandard;
import zombie.core.utils.UpdateLimit;

/**
 * knox-ferric's server tick rate (`KNOX_FERRIC_TICK_HZ`, wall 5), for Project Zomboid 42.22.2.
 *
 * <p>The dedicated server's main loop runs a tick when {@code limit.Check()} is true, where
 * {@code limit} is {@code new UpdateLimit(100L)} made once in {@code GameServer.main}: 10 Hz, set
 * by that long literal (not by {@code setLockFPS(10)}, which only seeds the loop's FPS estimate).
 * ferric's {@code redirect_call} sends the four {@code UpdateLimit.Check()} calls in
 * {@code GameServer.main} here ({@link #check}). The tick limiter is the one whose delay is the
 * stock 100 ms; the other three (2000, 1000 and 1000 ms, static fields) pass untouched. The tick
 * limiter gets the armed period with its own {@code setUpdatePeriod}, and the stock
 * {@code Check} does the rest (including its catch-up after a late tick).
 *
 * <p>What a faster tick must not change: the game's clock and rates per real second. The server
 * derives {@code GameTime.fpsMultiplier} from the measured tick period, so movement and the clock
 * are per second already. The exception is {@code Rand.AdjustForFramerate(n)}, which on the
 * server is {@code n / 3} whatever the tick rate (a 1-in-n chance per 30 fps frame becomes 1-in-n/3
 * per 10 Hz tick). Its one {@code RandStandard.AdjustForFramerate} call is redirected to
 * {@link #adjust}, which first scales {@code n} by {@code hz / 10}, so a chance per tick stays the
 * same chance per second. All 47 Java callers go through {@code Rand.AdjustForFramerate}
 * ({@code javap}); no vanilla Lua calls it.
 *
 * <p>Each half waits for proof of the other: the period changes only after {@link #adjust} has
 * been called once, and {@link #adjust} scales only after the tick limiter came through
 * {@link #check}. A redirect that did not apply leaves the server at the stock 10 Hz.
 */
public final class TickGate {
    private TickGate() {}

    /** The stock tick limiter's delay, {@code GameServer.main}'s {@code new UpdateLimit(100L)}. */
    public static final long STOCK_TICK_MS = 100L;

    private static volatile int hz = 10;
    private static volatile long periodMs;
    private static UpdateLimit tick;

    private static long tickChecks, otherChecks, periodSets, adjustCalls, adjustScaled;
    private static double markHours = Double.NaN;

    /** Length of the array {@link #stats} fills. */
    public static final int OUT_LEN = 7;

    /** The asked rate: the tick period becomes {@code round(1000 / hz)} ms (stock: 10 Hz). */
    public static void arm(int rate) {
        int r = Math.max(1, Math.min(60, rate));
        hz = r;
        periodMs = Math.round(1000.0 / r);
    }

    /** Redirect target of the {@code UpdateLimit.Check()} calls in {@code GameServer.main}. */
    public static boolean check(UpdateLimit u) {
        long p = periodMs;
        if (p > 0) {
            if (tick == null && u.getDelay() == STOCK_TICK_MS) {
                tick = u;
            }
            if (u == tick) {
                tickChecks++;
                // Only once adjust's redirect is proven too: never a faster tick with unscaled chances.
                if (adjustCalls > 0 && u.getDelay() != p) {
                    u.setUpdatePeriod(p);
                    periodSets++;
                }
            } else {
                otherChecks++;
            }
        }
        return u.Check();
    }

    /** {@code n} scaled from a 10 Hz tick to the armed rate (stock when 10 Hz or n not positive). */
    public static int scale(int n, int rate) {
        if (rate == 10 || n <= 0) {
            return n;
        }
        long m = Math.round((double) n * rate / 10.0);
        return (int) Math.max(1, Math.min(Integer.MAX_VALUE, m));
    }

    /** Redirect target of {@code Rand.AdjustForFramerate}'s one {@code RandStandard} call. */
    public static int adjust(RandStandard r, int n) {
        // Only once the tick limiter came through check: never scaled chances at the stock tick.
        int rate = tick != null ? hz : 10;
        adjustCalls++;
        if (rate == 10) {
            return r.AdjustForFramerate(n);
        }
        int m = scale(n, rate);
        if (m != n) {
            adjustScaled++;
        }
        return r.AdjustForFramerate(m);
    }

    /** For TickGateCheck, which cannot load the game's RandStandard: counts one adjust call. */
    public static void testAdjustSeen() {
        adjustCalls++;
    }

    /** Notes the world's age now (the start of the measured ticks). */
    public static void mark() {
        GameTime t = GameTime.getInstance();
        markHours = t == null ? Double.NaN : t.getWorldAgeHours();
    }

    /** Game milliseconds since {@link #mark}, or -1. */
    static long gameMillisSinceMark() {
        GameTime t = GameTime.getInstance();
        if (t == null || Double.isNaN(markHours)) {
            return -1;
        }
        return Math.round((t.getWorldAgeHours() - markHours) * 3_600_000.0);
    }

    /**
     * Counters, in this order: tick limiter checks, other limiter checks, period sets,
     * AdjustForFramerate calls, of them scaled, the armed period in ms (0: not armed), game
     * milliseconds since {@link #mark} (-1: no mark).
     */
    public static void stats(int[] out) {
        long[] v = {tickChecks, otherChecks, periodSets, adjustCalls, adjustScaled, periodMs, gameMillisSinceMark()};
        for (int i = 0; i < Math.min(out.length, v.length); i++) {
            out[i] = (int) Math.min(Integer.MAX_VALUE, v[i]);
        }
    }
}
