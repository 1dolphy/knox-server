package zombie.characters;

import java.util.concurrent.atomic.AtomicInteger;

public class IsoZombie {
    public static final AtomicInteger STOCK_WALK_SPEED = new AtomicInteger();

    public void setSpeedTypeFromWalkType() {
        STOCK_WALK_SPEED.incrementAndGet();
    }
}
