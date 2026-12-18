package zombie.characters;

import java.util.concurrent.atomic.AtomicInteger;

public class NetworkZombieVariables {
    public static final AtomicInteger STOCK_SET_FLAGS = new AtomicInteger();

    public static void setBooleanVariables(IsoZombie z, short rawFlags) {
        STOCK_SET_FLAGS.incrementAndGet();
    }
}
