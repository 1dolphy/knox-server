import java.lang.invoke.MethodHandles;
import knox.ferric.SoundRelevance;

/**
 * Checks that knox.ferric.SoundRelevance can reach the package-private
 * zombie.vehicleNetworkSound.server.Connection.isRelevant from Knox's own package, with the signed
 * game jar on the class path (part 4 series 12's first try put a class inside the game's package,
 * and the JVM refused it). Control: the same private lookup into java.lang.String, a class of a
 * named module that is not open, must be refused. Needs the game jar. Exit 0 on success.
 *
 *   javac -cp <game jar> -d <out> java/knox/ferric/SoundRelevance.java
 *   java -cp <out>:<game jar> java/check/SoundRelevanceCheck.java
 */
public final class SoundRelevanceCheck {
    public static void main(String[] args) throws Exception {
        boolean reach = SoundRelevance.reachable();
        boolean controlRefused;
        try {
            MethodHandles.privateLookupIn(String.class, MethodHandles.lookup());
            controlRefused = false;
        } catch (IllegalAccessException e) {
            controlRefused = true;
        }
        boolean ok = reach && controlRefused;
        System.out.println((ok ? "SoundRelevanceCheck: OK" : "SoundRelevanceCheck: FAIL") + " (Connection.isRelevant reachable: " + reach
                + "; control, a private lookup into java.lang.String refused: " + controlRefused + ")");
        if (!ok) {
            System.exit(1);
        }
    }
}
