package knox.ferric;

import java.util.AbstractSet;
import java.util.Iterator;
import java.util.NoSuchElementException;

/**
 * A read-only {@code Set} view of some elements of a snapshot array, in index order, then one
 * optional extra element: what knox-ferric hands a filtered loop instead of a
 * {@code LinkedHashSet} it filled one JNI {@code add} call at a time.
 *
 * <p>knox-ferric owns one instance per hook. Before each loop it sets {@link #items} (when the
 * snapshot was rebuilt), copies the chosen indices into {@link #idx} with one
 * {@code SetIntArrayRegion}, and sets {@link #n} and {@link #extra}; the loop only iterates.
 * The indices are strictly ascending and the extra element is not among the indexed ones, so
 * the view holds each element once. Nothing here changes while a loop iterates (one thread, one
 * loop at a time).
 */
public final class Subset extends AbstractSet<Object> {
    public Object[] items = new Object[0];
    public int[] idx = new int[256];
    public int n;
    public Object extra;

    @Override
    public int size() {
        return n + (extra != null ? 1 : 0);
    }

    @Override
    public Iterator<Object> iterator() {
        return new Iterator<Object>() {
            private int i;

            @Override
            public boolean hasNext() {
                return i < n || (i == n && extra != null);
            }

            @Override
            public Object next() {
                if (i < n) {
                    return items[idx[i++]];
                }
                if (i == n && extra != null) {
                    i++;
                    return extra;
                }
                throw new NoSuchElementException();
            }
        };
    }
}
