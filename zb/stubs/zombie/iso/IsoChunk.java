package zombie.iso;

import java.io.IOException;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.zip.CRC32;
import zombie.network.ClientChunkRequest;

public class IsoChunk {
    public static final AtomicInteger STOCK_SAVE_LOADED = new AtomicInteger();

    public void SaveLoadedChunk(ClientChunkRequest.Chunk req, CRC32 crc) throws IOException {
        STOCK_SAVE_LOADED.incrementAndGet();
    }
}
