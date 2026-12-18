package zombie.popman;

import java.util.concurrent.atomic.AtomicInteger;
import zombie.network.IConnection;

public class NetworkZombieList {
    public static final AtomicInteger STOCK_GET = new AtomicInteger();

    public static class NetworkZombie {
        public final String tag;
        public NetworkZombie(String tag) { this.tag = tag; }
    }

    public static final NetworkZombie STOCK_MARKER = new NetworkZombie("stock");

    public NetworkZombie getNetworkZombie(IConnection conn) {
        STOCK_GET.incrementAndGet();
        return STOCK_MARKER;
    }
}
