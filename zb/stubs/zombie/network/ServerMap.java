package zombie.network;

import java.util.concurrent.atomic.AtomicInteger;

public class ServerMap {
    public static final AtomicInteger STOCK_PRE = new AtomicInteger();
    public static final AtomicInteger STOCK_POST = new AtomicInteger();
    public static final AtomicInteger STOCK_SAVE_ALL = new AtomicInteger();

    public void preupdate() {
        STOCK_PRE.incrementAndGet();
    }

    public void postupdate() {
        STOCK_POST.incrementAndGet();
    }

    public void SaveAll() {
        STOCK_SAVE_ALL.incrementAndGet();
    }
}
