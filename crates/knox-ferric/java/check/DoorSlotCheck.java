import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import knox.ferric.DoorSlot;

/**
 * Checks knox.ferric.DoorSlot's rule (the slot the front door names). Exit 0 on success. It calls
 * the rule only, never {@code freeSlot()}, so no game class is initialised. The folder is the
 * system property {@code doorslot.dir} (check.sh: {@code target/check_java/doorslot}).
 *
 * <ul>
 *   <li>Crossing walkers in their own order: B holds keepers in slots 0 and 1; walkers whose A
 *       slots are 7, 3 and 5 log in on B in that order and get 7, 3 and 5. Control: the switch
 *       off, the same logins get stock's 2, 3 and 4 (ids that the door would refuse).
 *   <li>Each way the door's slot is not used falls back to the stock lowest free slot, counted:
 *       no file, a slot already taken, a slot past the connection cap, junk, a negative number, an
 *       over-long file, no connection; a full server gives -1 as stock does.
 *   <li>File names are hex: a username such as {@code ../x} reads only its own hex file.
 * </ul>
 */
public class DoorSlotCheck {
    static int failures;

    static void expect(boolean ok, String what) {
        if (!ok) {
            failures++;
            System.out.println("FAIL: " + what);
        }
    }

    static Path dir;

    static void write(String user, String body) throws Exception {
        Files.writeString(dir.resolve(DoorSlot.fileName(user)), body, StandardCharsets.US_ASCII);
    }

    /** A server's slot table: logs one player in, as receiveClientConnect does with the slot. */
    static int login(boolean[] used, String user) {
        int s = invoke(user, true, used.length, used);
        if (s >= 0) {
            used[s] = true;
        }
        return s;
    }

    static int invoke(String user, boolean haveConnection, int max, boolean[] used) {
        try {
            var m = DoorSlot.class.getDeclaredMethod("choose", String.class, boolean.class, int.class, int.class,
                    java.util.function.IntPredicate.class);
            m.setAccessible(true);
            return (int) m.invoke(null, user, haveConnection, max, used.length, (java.util.function.IntPredicate) i -> !used[i]);
        } catch (ReflectiveOperationException e) {
            throw new RuntimeException(e);
        }
    }

    static List<Integer> crossing(boolean on) throws Exception {
        DoorSlot.testReset(on, dir);
        boolean[] b = new boolean[16];
        login(b, "keeper0");
        login(b, "keeper1");
        List<Integer> got = new ArrayList<>();
        for (String w : new String[] {"walker7", "walker3", "walker5"}) {
            got.add(login(b, w));
        }
        return got;
    }

    public static void main(String[] args) throws Exception {
        dir = Path.of(System.getProperty("doorslot.dir", "target/check_java/doorslot"));
        Files.createDirectories(dir);
        try (var old = Files.list(dir)) {
            for (Path p : (Iterable<Path>) old::iterator) {
                Files.delete(p);
            }
        }
        write("keeper0", "0");
        write("keeper1", "1\n");
        write("walker7", "7\n");
        write("walker3", " 3 ");
        write("walker5", "5");
        int[] s = new int[DoorSlot.OUT_LEN];

        // Walkers crossing in their own order keep their slots; the control does not.
        List<Integer> on = crossing(true);
        expect(on.equals(List.of(7, 3, 5)), "on: walkers got " + on);
        DoorSlot.stats(s);
        expect(s[0] == 1 && s[1] == 5 && s[2] == 5 && s[3] == 0 && s[7] == 0, "on: stats " + Arrays.toString(s));
        List<Integer> off = crossing(false);
        expect(off.equals(List.of(2, 3, 4)), "control (off): walkers got " + off);
        DoorSlot.stats(s);
        expect(s[0] == 0 && s[1] == 0 && s[7] == 5, "off: stats " + Arrays.toString(s));

        // Every fallback gives the stock lowest free slot, and is counted.
        DoorSlot.testReset(true, dir);
        boolean[] b = new boolean[8];
        b[0] = b[1] = true;
        expect(invoke("nobody", true, 8, b) == 2, "no file: not the lowest free slot");
        b[6] = true;
        write("sits-on-6", "6");
        expect(invoke("sits-on-6", true, 8, b) == 2, "taken: not the lowest free slot");
        write("past-cap", "8");
        expect(invoke("past-cap", true, 8, b) == 2, "past the cap: not the lowest free slot");
        write("past-cap-only", "5");
        expect(invoke("past-cap-only", true, 5, b) == 2, "past max (5 of 5): not the lowest free slot");
        write("junk", "seven");
        expect(invoke("junk", true, 8, b) == 2, "junk: not the lowest free slot");
        write("negative", "-1");
        expect(invoke("negative", true, 8, b) == 2, "negative: not the lowest free slot");
        write("huge", "99999999999");
        expect(invoke("huge", true, 8, b) == 2, "overflow: not the lowest free slot");
        write("long", "4" + " ".repeat(40));
        expect(invoke("long", true, 8, b) == 2, "an over-long file was read as a slot");
        write("empty", "");
        expect(invoke("empty", true, 8, b) == 2, "empty: not the lowest free slot");
        expect(invoke("walker7", false, 8, b) == 2, "no connection: not the lowest free slot");
        expect(invoke(null, true, 8, b) == 2, "no username: not the lowest free slot");
        DoorSlot.stats(s);
        // none: nobody, null user (2); taken 1; bad: past-cap, past-cap-only, junk, negative, huge, long, empty (7); no connection 1
        expect(s[1] == 11 && s[2] == 0 && s[3] == 2 && s[4] == 1 && s[5] == 7 && s[6] == 1, "fallback stats " + Arrays.toString(s));

        // A full server: -1, as stock.
        boolean[] full = new boolean[4];
        Arrays.fill(full, true);
        write("late", "2");
        expect(invoke("late", true, 4, full) == -1, "a full server did not give -1");

        // Hex names: "../x" reads only its own hex file, never a path built from the name.
        DoorSlot.testReset(true, dir);
        Path sub = dir.resolve("sub");
        Files.createDirectories(sub);
        DoorSlot.testReset(true, sub);
        Files.writeString(dir.resolve("x"), "3"); // what a path-built name "../x" would reach
        boolean[] h = new boolean[8];
        expect(invoke("../x", true, 8, h) == 0, "a username naming a path reached a file outside the folder");
        Files.writeString(sub.resolve(DoorSlot.fileName("../x")), "6");
        expect(invoke("../x", true, 8, h) == 6, "the hex file for ../x was not used");
        expect(DoorSlot.fileName("ab").equals("6162") && DoorSlot.fileName("é").equals("c3a9"), "file names are not lowercase UTF-8 hex");

        if (failures > 0) {
            System.out.println("DoorSlotCheck: FAILED (" + failures + ")");
            System.exit(1);
        }
        System.out.println("DoorSlotCheck: OK (walkers crossing in their own order keep slots 7, 3, 5; control (off): 2, 3, 4; "
                + "11 fallbacks to the stock lowest free slot, each counted; a full server gives -1; hex names reach no other file)");
    }
}
