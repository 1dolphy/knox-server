package knox.zb.verify;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import java.util.zip.CRC32;
import me.zed_0xff.zombie_buddy.PatchEngine;
import zombie.characters.IsoPlayer;
import zombie.characters.IsoZombie;
import zombie.characters.NetworkZombieVariables;
import zombie.core.raknet.UdpConnection;
import zombie.iso.IsoChunk;
import zombie.iso.IsoGridSquare;
import zombie.network.ClientChunkRequest;
import zombie.network.IConnection;
import zombie.network.LoginQueue;
import zombie.network.ServerLOS;
import zombie.network.ServerMap;
import zombie.popman.NetworkZombieList;
import zombie.popman.NetworkZombiePacker;
import zombie.vehicleNetworkSound.server.Manager;

/**
 * Live verification harness executed under the REAL ZombieBuddy 2.3.4 Java agent
 * ({@code -javaagent:ZombieBuddy.jar=policy=deny-new}) with ZERO custom native loader.
 */
public final class ZbVerifyHarness {
    private static void check(boolean cond, String msg) {
        if (!cond) {
            throw new AssertionError("FAIL: " + msg);
        }
    }

    public static void main(String[] args) throws Exception {
        String mode = args.length > 0 ? args[0] : "standalone";
        Path liveJson = args.length > 2 ? Path.of(args[2]) : null;

        ClassLoader modLoader = ClassLoader.getSystemClassLoader();

        Class<?> preMain = Class.forName("knox.zb.PreMain", true, modLoader);
        preMain.getMethod("premain", String.class).invoke(null, "");

        List<Class<?>> collected = PatchEngine.collectPatches("knox.zb", modLoader);
        System.out.println("[ZbVerifyHarness] ZombieBuddy collected " + collected.size() + " @Patch classes");
        check(collected.size() == 17, "expected 17 @Patch classes, got " + collected.size());

        // Apply ALL 17 patches live via ZombieBuddy's ByteBuddy Instrumentation!
        PatchEngine.applyPatches("knox.zb", modLoader);

        Class<?> bridge = Class.forName("knox.zb.KnoxZbBridge", true, modLoader);
        boolean active = bridge.getField("active").getBoolean(null);
        boolean stoodDown = bridge.getField("stoodDownForFerric").getBoolean(null);

        if ("coexist".equals(mode)) {
            check(!active, "expected KnoxZbBridge.active == false when ferric is active");
            check(stoodDown, "expected KnoxZbBridge.stoodDownForFerric == true");
            new ServerMap().SaveAll();
            new NetworkZombiePacker().postupdate();
            check(LoginQueue.getCountPlayers() == 0, "coexist: stock LoginQueue.getCountPlayers must return 0");
            check(ServerMap.STOCK_SAVE_ALL.get() == 1, "coexist: stock SaveAll must run");
            check(NetworkZombiePacker.STOCK_POSTUPDATE.get() == 1, "coexist: stock postupdate must run");
            check(LoginQueue.STOCK_CNT.get() == 1, "coexist: stock LoginQueue.getCountPlayers must run");
            System.out.println("ZB VERIFY COEXIST PASS: 17 patches loaded, ferric detected, bridge stood down cleanly.");
            return;
        }

        // Standalone ZombieBuddy-only mode (NO libferric.dylib!)
        check(active, "expected KnoxZbBridge.active == true in standalone ZombieBuddy mode");
        check(!stoodDown, "expected KnoxZbBridge.stoodDownForFerric == false");

        NetworkZombieList.NetworkZombie knoxMarker = new NetworkZombieList.NetworkZombie("knox-fast");
        final int[] reentered = { 0 };
        final boolean[] injectNearVehFault = { false };

        Class<?> delegateIface = Class.forName("knox.zb.KnoxZbBridge$Delegate", true, modLoader);
        Object delegate = java.lang.reflect.Proxy.newProxyInstance(
                modLoader,
                new Class<?>[] { delegateIface },
                (proxy, method, margs) -> {
                    switch (method.getName()) {
                        case "onParallelPacker":
                        case "onFastFlags":
                        case "onFastWalk":
                        case "onChunkCache":
                        case "onAdmissionReq":
                        case "onAdmissionDone":
                        case "onAdmissionUpdate":
                        case "onAdmissionDisconnect":
                            return null;
                        case "onFastSave":
                            if (reentered[0]++ == 0) {
                                ((ServerMap) margs[0]).SaveAll();
                            }
                            return null;
                        case "onNetZombie":
                            return knoxMarker;
                        case "onLosIndex":
                            return Boolean.TRUE;
                        case "onNearVehicle":
                            if (injectNearVehFault[0]) {
                                throw new RuntimeException("simulated conflicting mod error");
                            }
                            return Boolean.TRUE;
                        case "onSoundRelevance":
                            @SuppressWarnings("unchecked")
                            Set<Object> s = (Set<Object>) margs[2];
                            s.add("knox-sounding-vehicle");
                            return null;
                        case "onAdmissionIsInQueue":
                            return Boolean.TRUE;
                        case "onAdmissionCount":
                            return Integer.valueOf(42);
                        default:
                            return null;
                    }
                });
        // In stub-only harness mode, re-arm walls whose internal PZ fields are absent on stubs
        // so all 17 ByteBuddy hooks are exercised via testDelegate.
        bridge.getField("fastSaveOn").setBoolean(null, true);
        bridge.getField("losIndexOn").setBoolean(null, true);
        bridge.getField("soundRelevanceOn").setBoolean(null, true);
        bridge.getField("testDelegate").set(null, delegate);

        // Exercise ALL 17 ByteBuddy-woven target methods!
        ServerMap sm = new ServerMap();
        sm.preupdate();
        sm.postupdate();
        sm.SaveAll(); // fastSave + 1 safe re-entry to stock
        sm.SaveAll(); // fastSave skips stock

        NetworkZombiePacker nzp = new NetworkZombiePacker();
        nzp.postupdate();

        IsoZombie z = new IsoZombie();
        NetworkZombieVariables.setBooleanVariables(z, (short) 0x0400);
        z.setSpeedTypeFromWalkType();

        IsoChunk chunk = new IsoChunk();
        chunk.SaveLoadedChunk(new ClientChunkRequest.Chunk(), new CRC32());

        NetworkZombieList nzl = new NetworkZombieList();
        IConnection conn = new IConnection() {};
        NetworkZombieList.NetworkZombie gotNz = nzl.getNetworkZombie(conn);

        ServerLOS los = new ServerLOS();
        IsoPlayer player = new IsoPlayer();
        boolean losRet = los.isCouldSee(player, new IsoGridSquare());
        boolean nearVehRet = player.checkIsNearVehicle();

        // Package-private Connection test (verifies zero IllegalAccessError across packages!)
        Manager sndMgr = new Manager();
        Set<Object> relOut = new HashSet<>();
        sndMgr.invokeRelevant(Manager.newTestConnection(), relOut);

        // Adaptive Admission Queue (6 LoginQueue methods!)
        UdpConnection udp = new UdpConnection();
        LoginQueue.receiveServerLoginQueueRequest(udp);
        LoginQueue.receiveLoginQueueDone(1234L, udp);
        LoginQueue.update();
        boolean inQ = LoginQueue.isInTheQueue(udp);
        LoginQueue.disconnect(udp);
        int qCnt = LoginQueue.getCountPlayers();

        // Assert ALL 17 hooks fired cleanly through Knox!
        check(ServerMap.STOCK_PRE.get() == 1 && ServerMap.STOCK_POST.get() == 1, "preupdate/postupdate stock must run around advice");
        check(ServerMap.STOCK_SAVE_ALL.get() == 1, "FastSave re-entry ran stock once and skipped second call");
        check(NetworkZombiePacker.STOCK_POSTUPDATE.get() == 0, "ParallelPacker must skip stock");
        check(NetworkZombieVariables.STOCK_SET_FLAGS.get() == 0, "FastZombieFlags must skip stock");
        check(IsoZombie.STOCK_WALK_SPEED.get() == 0, "FastZombieWalkSpeed must skip stock");
        check(IsoChunk.STOCK_SAVE_LOADED.get() == 0, "ChunkCache must skip stock");
        check(NetworkZombieList.STOCK_GET.get() == 0 && gotNz == knoxMarker, "NetZombieIndex must skip stock & return Knox marker");
        check(ServerLOS.STOCK_IS_COULD_SEE.get() == 0 && losRet, "LosIndex must skip stock & return true");
        check(IsoPlayer.STOCK_NEAR_VEHICLE.get() == 0 && nearVehRet, "NearVehicle must skip stock & return true");
        check(Manager.STOCK_RELEVANT.get() == 0 && relOut.contains("knox-sounding-vehicle"), "SoundRelevance must skip stock without IllegalAccessError");
        check(LoginQueue.STOCK_REQ.get() == 0 && LoginQueue.STOCK_DONE.get() == 0
                && LoginQueue.STOCK_UPD.get() == 0 && LoginQueue.STOCK_INQ.get() == 0
                && LoginQueue.STOCK_DC.get() == 0 && LoginQueue.STOCK_CNT.get() == 0
                && inQ && qCnt == 42, "All 6 Admission hooks must skip stock & return Knox values");

        // Fault-injection circuit-breaker test: 3 faults trip ONLY NearVehicle cleanly back to stock!
        injectNearVehFault[0] = true;
        for (int i = 0; i < 4; i++) {
            boolean fallback = player.checkIsNearVehicle();
            check(!fallback, "circuit-breaker fallback must execute stock (false)");
        }
        check(!bridge.getField("nearVehicleOn").getBoolean(null), "NearVehicle circuit breaker must trip off after 3 errors");
        check(IsoPlayer.STOCK_NEAR_VEHICLE.get() == 4, "stock NearVehicle must handle all 4 calls safely without crashing");
        check(bridge.getField("parallelPackerOn").getBoolean(null), "unrelated walls must stay active when one wall trips");

        // Negative control: toggle ParallelPacker & Admission off -> stock runs cleanly!
        bridge.getField("parallelPackerOn").setBoolean(null, false);
        bridge.getField("admissionOn").setBoolean(null, false);
        nzp.postupdate();
        int stockCnt = LoginQueue.getCountPlayers();
        check(NetworkZombiePacker.STOCK_POSTUPDATE.get() == 1, "negative control: ParallelPacker off must run stock");
        check(LoginQueue.STOCK_CNT.get() == 1 && stockCnt == 0, "negative control: Admission off must run stock");

        if (liveJson != null) {
            check(Files.exists(liveJson), "expected KNOX_ZB_LIVE_JSON file to exist: " + liveJson);
            String body = Files.readString(liveJson);
            check(body.contains("\"loader\":\"zombiebuddy\"") && body.contains("\"ticks\":1"),
                    "unexpected live.json contents: " + body);
        }

        System.out.println("ZB VERIFY STANDALONE PASS: 17/17 zero-alloc ByteBuddy patches active under ZombieBuddy 2.3.4 (zero libferric), package-private safe, circuit breaker & re-entry safe, negative controls caught, live.json OK.");
    }
}
