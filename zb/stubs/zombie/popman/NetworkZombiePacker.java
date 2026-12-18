package zombie.popman;

import java.util.concurrent.atomic.AtomicInteger;

public class NetworkZombiePacker {
    public static final AtomicInteger STOCK_POSTUPDATE = new AtomicInteger();

    public void postupdate() {
        STOCK_POSTUPDATE.incrementAndGet();
    }
}
