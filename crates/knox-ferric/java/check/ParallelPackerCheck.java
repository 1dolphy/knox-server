import java.nio.ByteBuffer;
import java.util.Random;
import knox.ferric.ParallelPacker;
import zombie.network.NetworkVariables;
import zombie.network.packets.character.ZombiePacket;

/**
 * Byte-for-byte equivalence, negative-control, and multi-core benchmark for wall 0p
 * ({@link ParallelPacker}) against the real signed {@code projectzomboid.jar}.
 */
public final class ParallelPackerCheck {
    private static void check(boolean cond, String msg) {
        if (!cond) {
            throw new AssertionError("ParallelPackerCheck FAILED: " + msg);
        }
    }

    private static ZombiePacket makeRandomPacket(Random rng, short id) {
        ZombiePacket p = new ZombiePacket();
        p.id = id;
        // Exercise every single bit of the 8-bit update mask across the population.
        int mask = rng.nextInt(256);
        p.update = (byte) mask;
        p.x = 10_000f + rng.nextFloat() * 1000f;
        p.y = 9_000f + rng.nextFloat() * 1000f;
        p.z = (byte) rng.nextInt(4);
        p.outfitId = rng.nextInt();
        p.health = (short) rng.nextInt(2000);
        NetworkVariables.WalkType[] walks = NetworkVariables.WalkType.values();
        p.walkType = walks[rng.nextInt(walks.length)];
        p.booleanVariables = (short) rng.nextInt(1 << 14);
        p.target = (short) (rng.nextInt(500) - 1);
        p.timeSinceSeenFlesh = (short) rng.nextInt(5000);
        p.smParamTargetAngle = (short) rng.nextInt(6283);
        p.dirAngleRads = rng.nextFloat() * 6.283185f;
        p.speedMod = (short) (800 + rng.nextInt(400));
        p.predictionType = (byte) rng.nextInt(4);
        p.realX = p.x + rng.nextFloat();
        p.realY = p.y + rng.nextFloat();
        p.realZ = p.z;
        NetworkVariables.ZombieState[] states = NetworkVariables.ZombieState.values();
        p.realState = states[rng.nextInt(states.length)];
        p.sharedGrappleType = (mask & 0x80) != 0 ? (rng.nextBoolean() ? "Grab" : "Bite") : "";
        p.skinTextureIndex = rng.nextInt(8);
        return p;
    }

    private static boolean buffersEqual(ByteBuffer a, ByteBuffer b) {
        int la = a.position();
        int lb = b.position();
        if (la != lb) {
            return false;
        }
        for (int i = 0; i < la; i++) {
            if (a.get(i) != b.get(i)) {
                return false;
            }
        }
        return true;
    }

    public static void main(String[] args) {
        try {
            // 1. Verify private lookups into real signed NetworkZombiePacker resolved.
            Throwable fail = ParallelPacker.lookupFailed();
            check(fail == null, "private lookup into NetworkZombiePacker failed: " + fail);

            // 2. Build 2,000 real ZombiePackets spanning all update masks + 500 connections.
            final int numZombies = 2000;
            final int numConns = 500;
            final int zombiesPerConn = 400;
            Random rng = new Random(0xC0FFEE_42L);

            ZombiePacket[] packets = new ZombiePacket[numZombies];
            short[] onlineIds = new short[numZombies];
            for (int i = 0; i < numZombies; i++) {
                short id = (short) (i + 1);
                onlineIds[i] = id;
                packets[i] = makeRandomPacket(rng, id);
            }

            int[][] connSel = new int[numConns][zombiesPerConn];
            boolean[] neighborFlags = new boolean[numConns];
            for (int c = 0; c < numConns; c++) {
                neighborFlags[c] = (c & 1) == 0;
                int base = (c * 3) % (numZombies - zombiesPerConn);
                for (int k = 0; k < zombiesPerConn; k++) {
                    connSel[c][k] = base + k;
                }
            }

            final int bufCap = zombiesPerConn * 128 + 64;
            ByteBuffer[] stockBufs = new ByteBuffer[numConns];
            ByteBuffer[] arena1Bufs = new ByteBuffer[numConns];
            ByteBuffer[] parBufs = new ByteBuffer[numConns];
            for (int c = 0; c < numConns; c++) {
                stockBufs[c] = ByteBuffer.allocate(bufCap);
                arena1Bufs[c] = ByteBuffer.allocate(bufCap);
                parBufs[c] = ByteBuffer.allocate(bufCap);
            }

            final int workers = Math.max(4, Math.min(12, Runtime.getRuntime().availableProcessors()));

            // 3. Exact byte-for-byte equivalence: Stock 1T vs Arena 1T vs Parallel Arena NT.
            ParallelPacker.corruptArenaByte = false;
            int stockBytes = ParallelPacker.packBatchOffline(packets, onlineIds, connSel, neighborFlags, stockBufs, false, 1);
            int arena1Bytes = ParallelPacker.packBatchOffline(packets, onlineIds, connSel, neighborFlags, arena1Bufs, true, 1);
            int parBytes = ParallelPacker.packBatchOffline(packets, onlineIds, connSel, neighborFlags, parBufs, true, workers);

            check(stockBytes > 0, "stock bytes must be positive");
            check(arena1Bytes == stockBytes, "arena 1T total bytes mismatch: " + arena1Bytes + " vs " + stockBytes);
            check(parBytes == stockBytes, "parallel arena total bytes mismatch: " + parBytes + " vs " + stockBytes);

            int diff1 = 0, diffPar = 0;
            for (int c = 0; c < numConns; c++) {
                if (!buffersEqual(stockBufs[c], arena1Bufs[c])) diff1++;
                if (!buffersEqual(stockBufs[c], parBufs[c])) diffPar++;
            }
            check(diff1 == 0, "arena 1T differed on " + diff1 + " connections");
            check(diffPar == 0, "parallel arena differed on " + diffPar + " connections");

            // 4. Negative control: flip 1 bit in Wire Arena -> must catch mismatch on every connection.
            ParallelPacker.corruptArenaByte = true;
            ParallelPacker.packBatchOffline(packets, onlineIds, connSel, neighborFlags, parBufs, true, workers);
            ParallelPacker.corruptArenaByte = false;
            int caught = 0;
            for (int c = 0; c < numConns; c++) {
                if (!buffersEqual(stockBufs[c], parBufs[c])) caught++;
            }
            check(caught == numConns, "negative control caught " + caught + "/" + numConns);

            // 5. Real-JAR head-to-head benchmark (C2 warmup + 20-tick measurement).
            for (int w = 0; w < 6; w++) {
                ParallelPacker.packBatchOffline(packets, onlineIds, connSel, neighborFlags, stockBufs, false, 1);
                ParallelPacker.packBatchOffline(packets, onlineIds, connSel, neighborFlags, arena1Bufs, true, 1);
                ParallelPacker.packBatchOffline(packets, onlineIds, connSel, neighborFlags, parBufs, true, workers);
            }

            final int iters = 20;
            long t0 = System.nanoTime();
            for (int i = 0; i < iters; i++) {
                ParallelPacker.packBatchOffline(packets, onlineIds, connSel, neighborFlags, stockBufs, false, 1);
            }
            long stockNs = System.nanoTime() - t0;

            long t1 = System.nanoTime();
            for (int i = 0; i < iters; i++) {
                ParallelPacker.packBatchOffline(packets, onlineIds, connSel, neighborFlags, arena1Bufs, true, 1);
            }
            long arena1Ns = System.nanoTime() - t1;

            long t2 = System.nanoTime();
            for (int i = 0; i < iters; i++) {
                ParallelPacker.packBatchOffline(packets, onlineIds, connSel, neighborFlags, parBufs, true, workers);
            }
            long parNs = System.nanoTime() - t2;

            double stockMs = stockNs / (iters * 1_000_000.0);
            double arena1Ms = arena1Ns / (iters * 1_000_000.0);
            double parMs = parNs / (iters * 1_000_000.0);
            double speedup1 = stockMs / Math.max(0.001, arena1Ms);
            double speedupPar = stockMs / Math.max(0.001, parMs);
            double gbps = (stockBytes / (parMs / 1000.0)) / (1024.0 * 1024.0 * 1024.0);

            System.out.printf(
                    "ParallelPackerCheck PASS (%d conns x %d zombies, %,d B/tick, 0 byte diffs, control=%d/%d caught | "
                            + "stock1T=%.2f ms vs arena1T=%.2f ms (%.1fx) vs parallel-%dt=%.2f ms (%.1fx, %.2f GiB/s))%n",
                    numConns, zombiesPerConn, stockBytes, caught, numConns,
                    stockMs, arena1Ms, speedup1, workers, parMs, speedupPar, gbps);
        } finally {
            ParallelPacker.shutdown();
        }
    }
}
