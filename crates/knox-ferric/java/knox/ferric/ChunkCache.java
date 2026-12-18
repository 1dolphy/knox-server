package knox.ferric;

import java.io.IOException;
import java.nio.ByteBuffer;
import java.util.HashMap;
import java.util.zip.CRC32;
import zombie.iso.IsoChunk;
import zombie.network.ClientChunkRequest;

/**
 * Same-tick serialized chunk download cache (wall 0n, {@code KNOX_FERRIC_CHUNK_CACHE=1}).
 *
 * <p>42.22.2's {@code GameServer.main()} walks every connected client in a tight loop and calls
 * {@code conn.getPlayerDownloadServer().update()}, which calls
 * {@code isoChunk.SaveLoadedChunk(req, crc32)} on the main thread (10.6% of the main thread at
 * 500 players). No world simulation mutates chunks between connections inside that loop. When
 * many players share a town or join together, the exact same {@code IsoChunk} is serialized
 * dozens of times in one tick.
 *
 * <p>This class redirects {@code IsoChunk.SaveLoadedChunk} inside
 * {@code PlayerDownloadServer.update}: on the first download of a chunk within a tick it runs the
 * stock call and caches the serialized bytes (from position 0 to {@code bb.position()}). Any
 * subsequent download of the same {@code (wx, wy)} and identical {@code IsoChunk} instance in the
 * same tick copies those exact bytes into the caller's {@code req.bb} instead of re-running
 * {@code IsoChunk.Save}.
 *
 * <p>{@link #clear()} is called by {@code knox-ferric} at {@code ServerMap.preupdate} and
 * {@code ServerMap.postupdate}, guaranteeing zero stale data across ticks and zero retained heap
 * between ticks.
 *
 * <p>Verify ({@code KNOX_FERRIC_CHUNK_CACHE_VERIFY=1}): on every cache hit, also runs stock
 * {@code SaveLoadedChunk} into a separate chunk request and verifies byte-for-byte equality.
 */
public final class ChunkCache {
    /** {@link #stats} length. */
    public static final int OUT_LEN = 10;
    /** Cap on distinct chunks cached within a single tick (bounds per-tick memory). */
    static final int MAX_ENTRIES = 1024;
    /** Default initial buffer capacity matching ClientChunkRequest.getByteBuffer. */
    static final int MIN_BUF_CAP = 16_384;

    static volatile boolean on = "1".equals(System.getenv("KNOX_FERRIC_CHUNK_CACHE"));

    public static void setEnabled(boolean enabled) {
        on = enabled;
    }
    static volatile boolean verify = "1".equals(System.getenv("KNOX_FERRIC_CHUNK_CACHE_VERIFY"));
    /** Negative control for ChunkCacheCheck: flip 1 byte on a cache hit. */
    public static boolean corruptHit = false;

    /** Pure cacheable entry: chunk identity + serialized byte slice. */
    static final class Entry {
        final Object chunkRef;
        final byte[] data;
        final int len;

        Entry(Object chunkRef, byte[] data, int len) {
            this.chunkRef = chunkRef;
            this.data = data;
            this.len = len;
        }
    }

    /** Serializer seam so ChunkCacheCheck can test the cache logic offline without IsoChunk state. */
    public interface Serializer {
        void serialize(Object chunk, ClientChunkRequest.Chunk req, CRC32 crc) throws IOException;
    }

    private static final Serializer STOCK =
            (chunk, req, crc) -> ((IsoChunk) chunk).SaveLoadedChunk(req, crc);

    private static Thread owner;
    private static final HashMap<Long, Entry> CACHE = new HashMap<>(256);

    static long calls, stockPath, otherThread, hits, misses, bytesSaved, clears, verifyChecked, verifyDiffered;

    private ChunkCache() {}

    static long key(int wx, int wy) {
        return (((long) wx) << 32) | (wy & 0xFFFF_FFFFL);
    }

    /** Clears the same-tick cache (called from preupdate and postupdate). */
    public static void clear() {
        if (!CACHE.isEmpty()) {
            CACHE.clear();
        }
        clears++;
    }

    /**
     * Redirect target for {@code IsoChunk.SaveLoadedChunk(ClientChunkRequest$Chunk, CRC32)V}
     * inside {@code PlayerDownloadServer.update()V}.
     */
    public static void saveLoadedChunk(IsoChunk chunk, ClientChunkRequest.Chunk req, CRC32 crc) throws IOException {
        saveWith(chunk, req, crc, STOCK);
    }

    /** Core cache path, callable offline with a test {@link Serializer}. */
    public static void saveWith(Object chunk, ClientChunkRequest.Chunk req, CRC32 crc, Serializer ser)
            throws IOException {
        calls++;
        if (!on || chunk == null || req == null || crc == null) {
            stockPath++;
            ser.serialize(chunk, req, crc);
            return;
        }
        Thread t = Thread.currentThread();
        if (owner == null) {
            synchronized (ChunkCache.class) {
                if (owner == null) {
                    owner = t;
                }
            }
        }
        if (t != owner) {
            otherThread++;
            ser.serialize(chunk, req, crc);
            return;
        }

        long k = key(req.wx, req.wy);
        Entry e = CACHE.get(k);
        if (e != null && e.chunkRef == chunk) {
            hits++;
            bytesSaved += e.len;
            ByteBuffer bb = req.bb;
            if (bb == null || bb.capacity() < e.len || !bb.hasArray()) {
                bb = ByteBuffer.allocate(Math.max(e.len, MIN_BUF_CAP));
                req.bb = bb;
            } else {
                bb.clear();
            }
            bb.put(e.data, 0, e.len);
            if (corruptHit && e.len > 0) {
                bb.array()[e.len - 1] ^= 0x5A;
            }
            if (verify) {
                verifyChecked++;
                ClientChunkRequest.Chunk probe = new ClientChunkRequest.Chunk();
                probe.wx = req.wx;
                probe.wy = req.wy;
                probe.bb = ByteBuffer.allocate(Math.max(e.len, MIN_BUF_CAP));
                ser.serialize(chunk, probe, crc);
                if (!equalPrefix(bb, probe.bb)) {
                    verifyDiffered++;
                }
            }
            return;
        }

        misses++;
        ser.serialize(chunk, req, crc);
        ByteBuffer bb = req.bb;
        if (bb != null && bb.hasArray()) {
            int len = bb.position();
            if (len > 0 && CACHE.size() < MAX_ENTRIES) {
                byte[] copy = new byte[len];
                System.arraycopy(bb.array(), bb.arrayOffset(), copy, 0, len);
                CACHE.put(k, new Entry(chunk, copy, len));
            }
        }
    }

    static boolean equalPrefix(ByteBuffer a, ByteBuffer b) {
        if (a == null || b == null) {
            return a == b;
        }
        int la = a.position();
        int lb = b.position();
        if (la != lb) {
            return false;
        }
        byte[] aa = a.array();
        byte[] ba = b.array();
        int oa = a.arrayOffset();
        int ob = b.arrayOffset();
        for (int i = 0; i < la; i++) {
            if (aa[oa + i] != ba[ob + i]) {
                return false;
            }
        }
        return true;
    }

    /**
     * on, calls, stock_path, other_thread, hits, misses, bytes_saved, clears, verify_checked,
     * verify_differed.
     */
    public static void stats(int[] out) {
        long[] v = new long[] {
            on ? 1 : 0,
            calls,
            stockPath,
            otherThread,
            hits,
            misses,
            bytesSaved,
            clears,
            verifyChecked,
            verifyDiffered,
        };
        for (int i = 0; i < OUT_LEN && i < out.length; i++) {
            out[i] = (int) Math.min(Integer.MAX_VALUE, v[i]);
        }
    }

    /** For ChunkCacheCheck: reset state and flags without env vars. */
    public static void testReset(boolean onValue, boolean verifyValue) {
        CACHE.clear();
        owner = null;
        on = onValue;
        verify = verifyValue;
        corruptHit = false;
        calls = stockPath = otherThread = hits = misses = bytesSaved = clears = verifyChecked = verifyDiffered = 0;
    }
}
