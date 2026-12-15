import java.util.ArrayList;
import java.util.Iterator;
import java.util.List;
import java.util.NoSuchElementException;

import knox.ferric.Subset;

/**
 * Checks knox.ferric.Subset the way knox-ferric fills it (items, idx, n, extra set from outside):
 * it must iterate items[idx[0..n)] then extra, report that size, and end cleanly. Exit 0 on
 * success. Control: the same comparison against a wrong expectation must report a difference,
 * so a checker that accepted anything would fail here.
 *
 *   javac -d <out> java/knox/ferric/Subset.java && java -cp <out> java/check/SubsetCheck.java
 */
public final class SubsetCheck {
    static List<Object> walk(Subset s) {
        List<Object> out = new ArrayList<>();
        Iterator<Object> it = s.iterator();
        while (it.hasNext()) {
            out.add(it.next());
        }
        boolean threw = false;
        try {
            it.next();
        } catch (NoSuchElementException e) {
            threw = true;
        }
        if (!threw) {
            out.add("<no NoSuchElementException at the end>");
        }
        return out;
    }

    static boolean same(Subset s, List<Object> want) {
        return walk(s).equals(want) && s.size() == want.size() && s.isEmpty() == want.isEmpty();
    }

    public static void main(String[] args) {
        int failures = 0;
        Object[] items = {"a", "b", "c", "d", "e", "f", "g", "h", "i", "j"};
        Subset s = new Subset();
        s.items = items;
        s.idx[0] = 1; s.idx[1] = 3; s.idx[2] = 4; s.idx[3] = 8;
        s.n = 4;
        s.extra = "X";
        if (!same(s, List.of("b", "d", "e", "i", "X"))) { failures++; System.out.println("FAIL indexed + extra: " + walk(s)); }
        s.extra = null;
        if (!same(s, List.of("b", "d", "e", "i"))) { failures++; System.out.println("FAIL indexed only: " + walk(s)); }
        s.n = 0;
        if (!same(s, List.of())) { failures++; System.out.println("FAIL empty: " + walk(s)); }
        s.extra = "Y";
        if (!same(s, List.of("Y"))) { failures++; System.out.println("FAIL extra only: " + walk(s)); }
        // A larger idx array swapped in, as knox-ferric does when a loop needs more than it holds.
        s.idx = new int[1024];
        s.items = new Object[1000];
        List<Object> want = new ArrayList<>();
        for (int i = 0; i < 1000; i++) {
            s.items[i] = Integer.valueOf(i);
        }
        for (int i = 0; i < 500; i++) {
            s.idx[i] = 2 * i;
            want.add(Integer.valueOf(2 * i));
        }
        s.n = 500;
        s.extra = null;
        if (!same(s, want)) { failures++; System.out.println("FAIL grown idx"); }
        // Control: a wrong expectation (last element missing) must be caught.
        List<Object> wrong = new ArrayList<>(want.subList(0, 499));
        if (same(s, wrong)) { failures++; System.out.println("FAIL control: a wrong expectation was accepted"); }
        // Lists.fill: the list holds exactly the indexed elements, in order, after any old content.
        ArrayList<Object> list = new ArrayList<>(List.of("old", "stale"));
        knox.ferric.Lists.fill(list, s.items, s.idx, s.n);
        if (!list.equals(want)) { failures++; System.out.println("FAIL Lists.fill: " + list.size() + " elements"); }
        knox.ferric.Lists.fill(list, s.items, s.idx, 0);
        if (!list.isEmpty()) { failures++; System.out.println("FAIL Lists.fill to empty"); }
        if (failures == 0) {
            System.out.println("subset check: 7 cases match, control caught");
        }
        System.exit(failures == 0 ? 0 : 1);
    }
}
