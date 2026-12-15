package knox.ferric;

import java.util.Set;

import zombie.iso.IsoCell;

/**
 * The target of the one {@code IsoCell.getObjectList()} call in {@code IsoPlayer.updateLOS()}
 * (pc 137 in 42.22.2) and in {@code IsoAnimal.updateLOS()} (pc 26), installed by ferric's
 * {@code redirect_call} when {@code KNOX_FERRIC_REDIRECT=1}. knox-ferric's {@code updateLOS}
 * hooks put the filtered set in {@link #pending} just before the stock method runs and clear it
 * after; the loop's own call takes it once. Every other call (nothing pending, or another thread)
 * gets the stock set, so the stock {@code getObjectList} needs no hook at all.
 */
public final class ObjectListRedirect {
    private ObjectListRedirect() {}

    /** Set and cleared by knox-ferric through JNI, on the thread in {@link #owner}. */
    public static Set<?> pending;
    /** The server's main thread, set once by knox-ferric. */
    public static Thread owner;
    /** Calls that took the pending set, and calls that got the stock set (read by knox-ferric). */
    public static long taken;
    public static long passed;

    @SuppressWarnings("rawtypes")
    public static Set objectList(IsoCell cell) {
        Set s = pending;
        if (s != null && owner == Thread.currentThread()) {
            pending = null;
            taken++;
            return s;
        }
        passed++;
        return cell.getObjectList();
    }
}
