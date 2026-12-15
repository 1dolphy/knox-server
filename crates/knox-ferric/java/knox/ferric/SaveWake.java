package knox.ferric;

import java.util.concurrent.ConcurrentLinkedQueue;

/**
 * The player-save thread wakes when a save is queued (knox-frontdoor's crossing ask, board
 * decision 9; {@code KNOX_FERRIC_SAVE_WAKE=1}, set only by {@code layers.sh cross}).
 *
 * <p>42.22.2's {@code ServerPlayersVehicles$SPVThread.runInner()} is
 * {@code ServerPlayerDB.getInstance().process(); VehiclesDB2.instance.updateWorldStreamer();
 * Thread.sleep(500L);} with the {@code InterruptedException} caught, so a character queued by
 * {@code ServerPlayerDB.serverUpdateNetworkCharacter} (both overloads:
 * {@code charactersToSave.add(...)}) waits 0 to 500 ms for the next {@code process()}. A player
 * moving to the next server waits for that save.
 *
 * <p>Two redirects: the {@code add} in both overloads goes to {@link #add}, which adds as stock
 * does and then marks a save pending and wakes the thread; the {@code Thread.sleep} in
 * {@code runInner} goes to {@link #sleep}, which waits on a monitor up to the same time and ends
 * early when a save is pending. A save queued while the thread is not waiting (inside
 * {@code process()}) leaves the mark, so the next wait ends at once: none is missed. The save
 * itself, its order and its SQL are unchanged; only the pause before the next pass is shorter
 * when there is work. {@code updateWorldStreamer()} then runs once more per wake.
 *
 * <p>Off (the switch not "1"): {@code add} is the stock add and {@code sleep} is
 * {@code Thread.sleep}, counted.
 */
public final class SaveWake {
    /** {@link #stats} length. */
    public static final int OUT_LEN = 7;

    static volatile boolean on = "1".equals(System.getenv("KNOX_FERRIC_SAVE_WAKE"));
    /** The check's negative control: forget a save queued while the thread was not waiting. */
    public static boolean losePending = false;

    private static final Object LOCK = new Object();
    private static boolean pending;
    static long adds, sleeps, woken, timedOut, stockSleeps;

    private SaveWake() {}

    /** Replaces {@code charactersToSave.add(data)} in both {@code serverUpdateNetworkCharacter}. */
    @SuppressWarnings({"rawtypes", "unchecked"})
    public static boolean add(ConcurrentLinkedQueue q, Object o) {
        boolean r = q.add(o); // a null queue throws as the stock call would
        if (on) {
            synchronized (LOCK) {
                adds++;
                pending = true;
                LOCK.notifyAll();
            }
        }
        return r;
    }

    /** Replaces {@code Thread.sleep(ms)} in {@code SPVThread.runInner}. */
    public static void sleep(long ms) throws InterruptedException {
        if (!on || ms <= 0) {
            synchronized (LOCK) {
                stockSleeps++;
            }
            Thread.sleep(ms); // the stock call: its own checks (a negative time throws)
            return;
        }
        long end = System.nanoTime() + ms * 1_000_000L;
        synchronized (LOCK) {
            sleeps++;
            if (losePending) {
                pending = false;
            }
            while (!pending) {
                long left = end - System.nanoTime();
                if (left <= 0) {
                    timedOut++;
                    return;
                }
                LOCK.wait(Math.max(1L, (left + 999_999L) / 1_000_000L)); // an interrupt throws, as Thread.sleep does
            }
            pending = false;
            woken++;
        }
    }

    /** on, adds, sleeps, woken, timed out, stock sleeps, (reserved 0). */
    public static void stats(int[] out) {
        long[] v;
        synchronized (LOCK) {
            v = new long[] {on ? 1 : 0, adds, sleeps, woken, timedOut, stockSleeps, 0};
        }
        for (int i = 0; i < OUT_LEN && i < out.length; i++) {
            out[i] = (int) Math.min(Integer.MAX_VALUE, v[i]);
        }
    }

    /** For the check: switch and reset without the environment. */
    public static void testReset(boolean onValue) {
        synchronized (LOCK) {
            on = onValue;
            losePending = false;
            pending = false;
            adds = sleeps = woken = timedOut = stockSleeps = 0;
        }
    }
}
