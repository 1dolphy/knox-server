package zombie.network;

import java.util.concurrent.atomic.AtomicInteger;
import zombie.core.raknet.UdpConnection;

public class LoginQueue {
    public static final AtomicInteger STOCK_REQ = new AtomicInteger();
    public static final AtomicInteger STOCK_DONE = new AtomicInteger();
    public static final AtomicInteger STOCK_UPD = new AtomicInteger();
    public static final AtomicInteger STOCK_INQ = new AtomicInteger();
    public static final AtomicInteger STOCK_DC = new AtomicInteger();
    public static final AtomicInteger STOCK_CNT = new AtomicInteger();

    public static void receiveServerLoginQueueRequest(UdpConnection c) { STOCK_REQ.incrementAndGet(); }
    public static void receiveLoginQueueDone(long loadMs, UdpConnection c) { STOCK_DONE.incrementAndGet(); }
    public static void update() { STOCK_UPD.incrementAndGet(); }
    public static boolean isInTheQueue(UdpConnection c) { STOCK_INQ.incrementAndGet(); return false; }
    public static void disconnect(UdpConnection c) { STOCK_DC.incrementAndGet(); }
    public static int getCountPlayers() { STOCK_CNT.incrementAndGet(); return 0; }
}
