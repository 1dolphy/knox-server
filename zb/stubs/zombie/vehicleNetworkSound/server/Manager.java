package zombie.vehicleNetworkSound.server;

import java.util.Set;
import java.util.concurrent.atomic.AtomicInteger;

public class Manager {
    public static final AtomicInteger STOCK_RELEVANT = new AtomicInteger();

    public static Object newTestConnection() {
        return new Connection();
    }

    public void invokeRelevant(Object conn, Set<?> out) {
        getVehiclesRelevantToConnection((Connection) conn, out);
    }

    public void getVehiclesRelevantToConnection(Connection conn, Set<?> out) {
        STOCK_RELEVANT.incrementAndGet();
    }
}
