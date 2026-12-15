import java.nio.ByteBuffer;
import java.util.Random;
import java.util.zip.CRC32;
import knox.ferric.ChunkCache;
import zombie.network.ClientChunkRequest;

/**
 * Offline verification of knox.ferric.ChunkCache against the real ClientChunkRequest$Chunk class:
 *   1. Same-tick hits return byte-for-byte identical buffers across sizes 64 B .. 40 KB (growing
 *      past the 16 KB pool default) with verify=true reporting 0 diffs.
 *   2. clear() invalidates cached entries between ticks so mutated chunks re-serialize cleanly.
 *   3. Replacing the chunk object at the same (wx, wy) misses instead of serving the old object.
 *   4. Negative control: corruptHit=true flips 1 byte and verify MUST detect it (verifyDiffered > 0).
 */
public final class ChunkCacheCheck {
    static final class FakeChunk {
        int version;
        final int payloadLen;
        int serializations;

        FakeChunk(int version, int payloadLen) {
            this.version = version;
            this.payloadLen = payloadLen;
        }
    }

    static void check(boolean cond, String msg) {
        if (!cond) {
            throw new AssertionError("ChunkCacheCheck failed: " + msg);
        }
    }

    public static void main(String[] args) throws Exception {
        ChunkCache.Serializer ser = (obj, req, crc) -> {
            FakeChunk fc = (FakeChunk) obj;
            fc.serializations++;
            int total = 17 + fc.payloadLen;
            if (req.bb == null || req.bb.capacity() < total) {
                req.bb = ByteBuffer.allocate(total);
            } else {
                req.bb.clear();
            }
            req.bb.put((byte) 0x4B);
            req.bb.putInt(fc.version);
            req.bb.putInt(total);
            req.bb.putLong(0L);
            for (int i = 0; i < fc.payloadLen; i++) {
                req.bb.put((byte) ((fc.version * 31 + req.wx * 17 + req.wy * 13 + i) & 0xFF));
            }
            crc.reset();
            crc.update(req.bb.array(), 17, fc.payloadLen);
            req.bb.putLong(9, crc.getValue());
            req.bb.position(total);
        };

        // 1. Same-tick hits across mixed sizes (including > 16 KB buffer growth) with verify on.
        ChunkCache.testReset(true, true);
        CRC32 crc = new CRC32();
        Random rng = new Random(42);
        FakeChunk[] chunks = new FakeChunk[40];
        for (int i = 0; i < chunks.length; i++) {
            int sz = (i % 5 == 0) ? (24_000 + rng.nextInt(16_000)) : (64 + rng.nextInt(8_000));
            chunks[i] = new FakeChunk(i + 1, sz);
        }
        for (int round = 0; round < 6; round++) {
            for (int i = 0; i < chunks.length; i++) {
                ClientChunkRequest.Chunk req = new ClientChunkRequest.Chunk();
                req.wx = 100 + i;
                req.wy = 200 + (i % 7);
                req.bb = ByteBuffer.allocate(16_384);
                ChunkCache.saveWith(chunks[i], req, crc, ser);
                check(req.bb.position() == 17 + chunks[i].payloadLen, "wrong position for chunk " + i);
            }
        }
        int[] st = new int[ChunkCache.OUT_LEN];
        ChunkCache.stats(st);
        check(st[0] == 1, "expected on=1");
        check(st[4] == 200, "expected 200 hits, got " + st[4]);
        check(st[5] == 40, "expected 40 misses, got " + st[5]);
        check(st[8] == 200, "expected 200 verified, got " + st[8]);
        check(st[9] == 0, "expected 0 verify diffs, got " + st[9]);
        // Each chunk was serialized once on miss + 5 times by verify probe = 6
        check(chunks[0].serializations == 6, "unexpected serialization count: " + chunks[0].serializations);

        // 2. Without verify, each chunk is serialized ONCE per tick across 10 downloads.
        ChunkCache.testReset(true, false);
        FakeChunk c1 = new FakeChunk(7, 20_000);
        for (int i = 0; i < 10; i++) {
            ClientChunkRequest.Chunk req = new ClientChunkRequest.Chunk();
            req.wx = 5;
            req.wy = 9;
            req.bb = ByteBuffer.allocate(16_384);
            ChunkCache.saveWith(c1, req, crc, ser);
        }
        check(c1.serializations == 1, "same-tick downloads must serialize only once, got " + c1.serializations);

        // 3. clear() between ticks causes mutated chunk to re-serialize fresh bytes.
        c1.version = 8;
        ChunkCache.clear();
        ClientChunkRequest.Chunk req2 = new ClientChunkRequest.Chunk();
        req2.wx = 5;
        req2.wy = 9;
        ChunkCache.saveWith(c1, req2, crc, ser);
        check(c1.serializations == 2, "clear() must invalidate cache");
        check(req2.bb.getInt(1) == 8, "fresh version must be written after clear()");

        // 4. Different IsoChunk instance at same (wx, wy) misses immediately.
        FakeChunk c2 = new FakeChunk(99, 512);
        ClientChunkRequest.Chunk req3 = new ClientChunkRequest.Chunk();
        req3.wx = 5;
        req3.wy = 9;
        ChunkCache.saveWith(c2, req3, crc, ser);
        check(c2.serializations == 1 && req3.bb.getInt(1) == 99, "different chunk ref must miss");

        // 5. Negative control: corruptHit=true MUST be caught by verify.
        ChunkCache.testReset(true, true);
        ChunkCache.corruptHit = true;
        FakeChunk c3 = new FakeChunk(11, 1024);
        for (int i = 0; i < 2; i++) {
            ClientChunkRequest.Chunk req = new ClientChunkRequest.Chunk();
            req.wx = 1;
            req.wy = 2;
            ChunkCache.saveWith(c3, req, crc, ser);
        }
        ChunkCache.stats(st);
        check(st[8] == 1 && st[9] == 1, "negative control failed: corrupt hit not caught (" + st[8] + "/" + st[9] + ")");

        System.out.println("ChunkCacheCheck OK | 200 verified hits (0 diffs), same-tick 10->1 serializations, clear/ref-change invalidated, corrupt control caught");
    }
}
