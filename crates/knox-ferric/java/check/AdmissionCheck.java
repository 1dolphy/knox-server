import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Random;

import knox.ferric.Admission;

/**
 * Checks knox.ferric.Admission's queue ({@link Admission.Core}) offline, with strings for
 * connections. Needs the game jar on the class path (Admission's adapter names game types).
 * Exit 0 on success.
 *
 * <ul>
 *   <li>K slots: the first K of a flood are admitted at once, the rest wait in arrival order and
 *       are given places 1..n; a done slot goes to the first in line.
 *   <li>A priority join waits only behind priority joins and ignores MaxPlayers; the line waits
 *       while MaxPlayers is reached.
 *   <li>A slot whose time runs out is freed (counted), the connection is not otherwise touched; a
 *       connection that leaves is taken out of the line or its slot; asking twice keeps one place.
 *   <li>Random floods, dones, leaves and timeouts: never more than K loading, no one lost, everyone
 *       admitted in the end, admissions in arrival order within each line.
 *   <li>Control: a Core of 1,000,000 slots (no bound, the stock server with its queue off) admits a
 *       whole flood at once; a Core of 1 (stock's queue on) admits one.
 * </ul>
 *
 *   javac -cp <game jar> -d <out> java/knox/ferric/Admission.java
 *   java -cp <out>:<game jar> java/check/AdmissionCheck.java
 */
public final class AdmissionCheck {
    static int failures = 0;

    static void expect(boolean ok, String what) {
        if (!ok) {
            failures++;
            System.out.println("FAIL " + what);
        }
    }

    static List<String> names(List<Map.Entry<String, Integer>> places) {
        List<String> out = new ArrayList<>();
        for (Map.Entry<String, Integer> e : places) {
            out.add(e.getKey() + "@" + e.getValue());
        }
        return out;
    }

    public static void main(String[] args) {
        final long T = 60_000;
        // A flood into 3 slots.
        Admission.Core<String> q = new Admission.Core<>(3);
        int atOnce = 0;
        for (int i = 0; i < 10; i++) {
            atOnce += q.request("p" + i, false, true, 0, T) ? 1 : 0;
        }
        expect(atOnce == 3 && q.loadingCount() == 3 && q.waitingCount() == 7, "flood: 3 at once, 7 waiting (" + atOnce + ")");
        expect(names(q.places()).equals(List.of("p3@1", "p4@2", "p5@3", "p6@4", "p7@5", "p8@6", "p9@7")), "flood: places in arrival order " + names(q.places()));
        expect(q.fill(1, T, 100).isEmpty(), "no free slot, no admission");
        q.done("p1", 2);
        expect(q.fill(2, T, 100).equals(List.of("p3")), "a done slot goes to the first in line");
        expect(q.done("p9", 2) == -1, "done of a waiting connection gives no load time");
        expect(q.loadingCount() == 3, "done of a waiting connection frees nothing");
        // Priority.
        expect(!q.request("admin", true, false, 3, T), "priority waits while the slots are full");
        expect(names(q.places()).get(0).equals("admin@1"), "priority goes ahead of the line");
        expect(q.done("p0", 4) == 4, "load time measured from admission (p0 at 0)");
        expect(q.fill(4, T, 0).equals(List.of("admin")), "priority admitted though MaxPlayers is reached");
        q.done("p2", 5);
        expect(q.fill(5, T, 0).isEmpty(), "the line waits while MaxPlayers is reached");
        expect(q.fill(6, T, 1).equals(List.of("p4")), "the line moves when there is room");
        // Timeouts: p3 (admitted at 2), admin (4), p4 (6).
        expect(q.expire(2 + T - 1).isEmpty(), "no slot expires early");
        expect(q.expire(4 + T).equals(List.of("p3", "admin")), "slots past their time freed, oldest first");
        expect(q.timedOut == 2 && !q.contains("p3") && q.loadingCount() == 1, "timed out counted and freed");
        // Leaving and asking twice.
        q.leave("p6");
        expect(names(q.places()).equals(List.of("p5@1", "p7@2", "p8@3", "p9@4")), "a leaver's place closes up " + names(q.places()));
        expect(!q.request("p7", false, true, 7, T) && q.waitingCount() == 4, "asking twice keeps one place");
        q.leave("p4");
        expect(q.loadingCount() == 0 && q.left == 2, "a loading leaver frees its slot");
        expect(q.fill(8, T, 100).equals(List.of("p5", "p7", "p8")), "free slots filled in order");
        expect(q.admittedAtOnce == 3 && q.done == 3 && q.mostLoading == 3 && q.mostWaiting == 7, "counters " + q.admittedAtOnce + " " + q.done + " " + q.mostLoading + " " + q.mostWaiting);

        // Random: never more than K loading, no one lost, everyone in at the end, FIFO per line.
        Random r = new Random(7);
        int worst = 0, rounds = 0;
        for (int round = 0; round < 200; round++) {
            int k = 1 + r.nextInt(16);
            Admission.Core<Integer> c = new Admission.Core<>(k);
            List<Integer> loading = new ArrayList<>();
            List<Integer> admittedOrder = new ArrayList<>();
            int n = 50 + r.nextInt(400);
            long now = 0;
            int next = 0, gone = 0;
            boolean[] prio = new boolean[n];
            while (next < n || c.waitingCount() > 0 || !loading.isEmpty()) {
                now += 1 + r.nextInt(50);
                int op = r.nextInt(10);
                if (op < 4 && next < n) {
                    prio[next] = r.nextInt(20) == 0;
                    if (c.request(next, prio[next], true, now, T)) {
                        loading.add(next);
                        admittedOrder.add(next);
                    }
                    next++;
                } else if (op < 7 && !loading.isEmpty()) {
                    c.done(loading.remove(r.nextInt(loading.size())), now);
                } else if (op == 7 && r.nextInt(10) == 0 && (c.waitingCount() > 0 || !loading.isEmpty())) {
                    int who = r.nextInt(next == 0 ? 1 : next);
                    if (c.contains(who)) {
                        c.leave(who);
                        loading.remove((Integer) who);
                        gone++;
                    }
                } else if (op == 8) {
                    for (Integer t : c.expire(now)) {
                        loading.remove(t);
                    }
                }
                for (Integer a : c.fill(now, T, Integer.MAX_VALUE)) {
                    loading.add(a);
                    admittedOrder.add(a);
                }
                worst = Math.max(worst, c.loadingCount() - k);
                if (c.loadingCount() != loading.size()) {
                    failures++;
                    System.out.println("FAIL round " + round + ": the queue and the model disagree on who is loading");
                    break;
                }
            }
            rounds++;
            expect(c.waitingCount() == 0 && c.loadingCount() == 0, "round " + round + ": everyone through");
            expect(admittedOrder.size() + gone >= n && c.admitted == admittedOrder.size(), "round " + round + ": no one lost (" + admittedOrder.size() + " admitted, " + gone + " left, of " + n + ")");
            // Within each line, admission follows arrival.
            int lastP = -1, lastL = -1;
            boolean fifo = true;
            for (int a : admittedOrder) {
                if (prio[a]) {
                    fifo &= a > lastP;
                    lastP = a;
                } else {
                    fifo &= a > lastL;
                    lastL = a;
                }
            }
            expect(fifo, "round " + round + ": admitted in arrival order within each line");
        }
        expect(worst <= 0, "never more than K loading (worst over by " + worst + ")");

        // Controls: no bound admits the whole flood at once; one slot admits one.
        Admission.Core<Integer> stockOff = new Admission.Core<>(1_000_000);
        Admission.Core<Integer> stockOn = new Admission.Core<>(1);
        int off = 0, on1 = 0;
        for (int i = 0; i < 1000; i++) {
            off += stockOff.request(i, false, true, 0, T) ? 1 : 0;
            on1 += stockOn.request(i, false, true, 0, T) ? 1 : 0;
        }
        expect(off == 1000 && on1 == 1, "controls: unbounded admits " + off + " of 1000 at once, one slot admits " + on1);
        expect(Admission.slotsFrom(null) == 8 && Admission.slotsFrom("16") == 16 && Admission.slotsFrom("0") == 8
                && Admission.slotsFrom("x") == 8 && Admission.slotsFrom("5000") == 1024, "KNOX_FERRIC_ADMISSION_SLOTS parsing");


        // Pacer: grows while loads are quick and every slot is taken, shrinks on a slow load, a
        // timeout or a stall, never past its bounds, at most once per interval.
        Admission.Pacer pc = new Admission.Pacer(16, 4, 60, 20_000, 2_000, 1_000);
        expect(pc.step(0, true) == 18, "saturated with no load seen yet: one eighth up (" + pc.slots() + ")");
        expect(pc.step(1_000, true) == 18, "at most one step per interval");
        pc.loaded(9_000);
        expect(pc.step(2_000, false) == 18, "not saturated: no growth");
        int k = 18;
        for (long t = 4_000; t <= 60_000; t += 2_000) {
            pc.loaded(9_000);
            k = pc.step(t, true);
        }
        expect(k == 60 && pc.most == 60, "quick loads, always saturated: up to the ceiling (57 + 7 clamped to 60) and no further (" + k + ")");
        pc.loaded(31_000);
        expect(pc.step(62_000, true) == 45, "a load past 1.5 x target: a quarter fewer (" + pc.slots() + ")");
        pc.timedOut();
        expect(pc.step(64_000, true) == 33, "a timed-out slot: a quarter fewer (" + pc.slots() + ")");
        pc.period(1_500);
        expect(pc.step(66_000, true) == 24, "a main-loop stall: a quarter fewer (" + pc.slots() + ")");
        for (int i = 0; i < 20; i++) {
            pc.timedOut();
            pc.step(68_000 + i * 2_000L, true);
        }
        expect(pc.slots() == 4 && pc.downs >= 5, "never under the floor (" + pc.slots() + ")");
        expect(pc.downsLoad == 1 && pc.downsStall == 1 && pc.downsTimeout == pc.downs - 2 && pc.worstPeriodSeenMs == 1_500,
                "steps down counted by cause (" + pc.downsLoad + " load, " + pc.downsTimeout + " timeout, " + pc.downsStall + " stall)");
        Admission.Pacer slow = new Admission.Pacer(16, 4, 64, 20_000, 2_000, 1_000);
        slow.loaded(25_000);
        expect(slow.step(0, true) == 16, "average load over target, none past 1.5 x: hold (" + slow.slots() + ")");
        // Control: a pacer whose ceiling is its start (no MAX_SLOTS) never moves.
        Admission.Pacer fixed = new Admission.Pacer(16, 4, 16, 20_000, 2_000, 1_000);
        for (long t = 0; t < 100_000; t += 2_000) {
            fixed.loaded(1_000);
            fixed.step(t, true);
        }
        expect(fixed.slots() == 16 && fixed.ups == 0 && fixed.downs == 0, "control: ceiling = start, fixed at 16");
        expect(Admission.maxSlotsFrom(null) == 0 && Admission.maxSlotsFrom("64") == 64 && Admission.maxSlotsFrom("x") == 0
                && Admission.msFrom("15000", 20_000) == 15_000 && Admission.msFrom("5", 20_000) == 20_000, "pacer settings parsing");
        // The core takes a new count: more admitted from the line at once, and fewer never evicts.
        Admission.Core<Integer> grow = new Admission.Core<>(2);
        for (int i = 0; i < 10; i++) {
            grow.request(i, false, true, 0, T);
        }
        expect(grow.saturated(), "2 loading and 8 waiting: saturated");
        grow.setSlots(6);
        expect(grow.fill(1, T, 100).size() == 4 && grow.loadingCount() == 6, "raised to 6: four more admitted");
        grow.setSlots(3);
        expect(grow.loadingCount() == 6 && grow.fill(2, T, 100).isEmpty(), "lowered to 3: no one evicted, no one admitted");

        if (failures > 0) {
            System.out.println("AdmissionCheck: " + failures + " failures");
            System.exit(1);
        }
        System.out.println("AdmissionCheck: ok (" + rounds + " random rounds, never over K; pacer 16 -> 60 -> 4 within its bounds; controls: unbounded "
            + off + "/1000 at once, one slot " + on1 + ")");
    }
}
