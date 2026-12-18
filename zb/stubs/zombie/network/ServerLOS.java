package zombie.network;

import java.util.concurrent.atomic.AtomicInteger;
import zombie.characters.IsoPlayer;
import zombie.iso.IsoGridSquare;

public class ServerLOS {
    public static final AtomicInteger STOCK_IS_COULD_SEE = new AtomicInteger();

    public boolean isCouldSee(IsoPlayer p, IsoGridSquare sq) {
        STOCK_IS_COULD_SEE.incrementAndGet();
        return false;
    }
}
