package knox.ferric;

import zombie.characters.IsoGameCharacter;
import zombie.characters.IsoZombie;
import zombie.characters.animals.IsoAnimal;
import zombie.iso.IsoMovingObject;

/**
 * One call that reads what knox-ferric's hooks need from every element of a snapshot array,
 * instead of about six JNI calls per element: its kind and its position. {@code getX()} and
 * {@code getY()} return {@code IsoMovingObject}'s private {@code x} and {@code y} fields in 42.22.2
 * (javap), which is what the hooks read by JNI before.
 */
public final class Snapshot {
    /** Not an {@code IsoMovingObject} (or null): no position. */
    public static final byte OTHER = 0;
    public static final byte ANIMAL = 1;
    public static final byte ZOMBIE = 2;
    /** An {@code IsoGameCharacter} that is neither an animal nor a zombie (players among them). */
    public static final byte CHARACTER = 3;
    /** Any other {@code IsoMovingObject} (vehicles, physics objects). */
    public static final byte MOVING = 4;

    private Snapshot() {}

    /**
     * For {@code a[0..n)}: {@code kind[i]} as above and, for every moving object,
     * {@code xy[2i], xy[2i+1]}. The arrays must hold {@code n} and {@code 2n} entries.
     */
    public static void read(Object[] a, int n, byte[] kind, float[] xy) {
        for (int i = 0; i < n; i++) {
            Object o = a[i];
            if (!(o instanceof IsoMovingObject m)) {
                kind[i] = OTHER;
                continue;
            }
            if (o instanceof IsoAnimal) {
                kind[i] = ANIMAL;
            } else if (o instanceof IsoZombie) {
                kind[i] = ZOMBIE;
            } else if (o instanceof IsoGameCharacter) {
                kind[i] = CHARACTER;
            } else {
                kind[i] = MOVING;
            }
            xy[2 * i] = m.getX();
            xy[2 * i + 1] = m.getY();
        }
    }

    /**
     * The current position of {@code a[idx[j]]} for {@code j < n}, into {@code xy[2j], xy[2j+1]}
     * (NaN for an element that is not an {@code IsoMovingObject}): the LOS grid re-reads its
     * snapshot's characters with it before each query, because a player can move far within one
     * tick (the first position after joining, a teleport).
     */
    public static void readSome(Object[] a, int[] idx, int n, float[] xy) {
        for (int j = 0; j < n; j++) {
            if (a[idx[j]] instanceof IsoMovingObject m) {
                xy[2 * j] = m.getX();
                xy[2 * j + 1] = m.getY();
            } else {
                xy[2 * j] = Float.NaN;
                xy[2 * j + 1] = Float.NaN;
            }
        }
    }
}
