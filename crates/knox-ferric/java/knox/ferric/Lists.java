package knox.ferric;

import java.util.ArrayList;

/**
 * One call that fills an {@code ArrayList} with chosen elements of a snapshot array, in index
 * order: what knox-ferric's packer filter hands {@code NetworkZombiePacker.getZombieData} (whose
 * field is an {@code ArrayList}, so the {@link Subset} view cannot be used there), instead of one
 * JNI {@code add} call per element.
 */
public final class Lists {
    private Lists() {}

    /** {@code out} becomes {@code items[idx[0]], .., items[idx[n - 1]]}. */
    public static void fill(ArrayList<Object> out, Object[] items, int[] idx, int n) {
        out.clear();
        out.ensureCapacity(n);
        for (int i = 0; i < n; i++) {
            out.add(items[idx[i]]);
        }
    }
}
