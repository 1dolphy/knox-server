package zombie.characters;

import java.util.concurrent.atomic.AtomicInteger;

public class IsoGameCharacter {
    public static final AtomicInteger STOCK_NEAR_VEHICLE = new AtomicInteger();

    public boolean checkIsNearVehicle() {
        STOCK_NEAR_VEHICLE.incrementAndGet();
        return false;
    }
}
