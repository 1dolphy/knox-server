package knox.zb.verify;

import java.net.URL;
import java.net.URLClassLoader;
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
import zombie.iso.IsoChunk;
import zombie.iso.IsoGridSquare;
import zombie.network.ClientChunkRequest;
import zombie.network.IConnection;
import zombie.network.ServerLOS;
import zombie.network.ServerMap;
import zombie.popman.NetworkZombieList;
import zombie.popman.NetworkZombiePacker;
import zombie.vehicleNetworkSound.server.Connection;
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
        Path jarPath = Path.of(args[1]);
        Path liveJson = args.length > 2 ? Path.of(args[2]) : null;

        // 1. Load KnoxServer.jar via system classloader (matching ZombieBuddy's
        //    Instrumentation.appendToSystemClassLoaderSearch) & run PatchEngine!
        ClassLoader modLoader = ClassLoader.getSystemClassLoader();

        Class<?> preMain = Class.forName("knox.zb.PreMain", true, modLoader);
        preMain.getMethod("premain", String.class).invoke(null, "");

        List<Class<?>> collected = PatchEngine.collectPatches("knox.zb", modLoader);
        System.out.println("[ZbVerifyHarness] ZombieBuddy collected " + collected.size() + " @Patch classes");
        check(collected.size() == 11, "expected 11 @Patch classes, got " + collected.size());

        // Apply ALL 11 patches live via ZombieBuddy's ByteBuddy Instrumentation!
        PatchEngine.applyPatches("knox.zb", modLoader);

        Class<?> bridge = Class.forName("knox.zb.KnoxZbBridge", true, modLoader);
        boolean active = bridge.getField("active").getBoolean(null);
        boolean stoodDown = bridge.getField("stoodDownForFerric").getBoolean(null);

        if ("coexist".equals(mode)) {
            check(!active, "expected KnoxZbBridge.active == false when ferric is active");
            check(stoodDown, "expected KnoxZbBridge.stoodDownForFerric == true");
            // Call patched methods and verify stock runs untouched with 0 Knox-ZB interceptions.
            new ServerMap().SaveAll();
            new NetworkZombiePacker().postupdate();
            check(ServerMap.STOCK_SAVE_ALL.get() == 1, "coexist: stock SaveAll must run");
            check(NetworkZombiePacker.STOCK_POSTUPDATE.get() == 1, "coexist: stock postupdate must run");
            System.out.println("ZB VERIFY COEXIST PASS: 11 patches loaded, ferric detected, bridge stood down cleanly.");
            return;
        }

        // Standalone ZombieBuddy-only mode (NO libferric.dylib!)
        check(active, "expected KnoxZbBridge.active == true in standalone ZombieBuddy mode");
        check(!stoodDown, "expected KnoxZbBridge.stoodDownForFerric == false");

        // Install a verification delegate that tests:
        //  - Every patched method redirects to Knox & skips stock body (skipOn = true)
        //  - Return-value patches override @Patch.Return cleanly
        //  - Re-entry fallback calls stock cleanly without infinite recursion!
        NetworkZombieList.NetworkZombie knoxMarker = new NetworkZombieList.NetworkZombie("knox-fast");
        final int[] reentered = { 0 };
        Class<?> delegateIface = Class.forName("knox.zb.KnoxZbBridge$Delegate", true, modLoader);
        Object delegate = java.lang.reflect.Proxy.newProxyInstance(
                modLoader,
                new Class<?>[] { delegateIface },
                (proxy, method, margs) -> {
                    switch (method.getName()) {
                        case "onParallelPacker":
                            return null;
                        case "onFastFlags":
                            return null;
                        case "onFastWalk":
                            return null;
                        case "onFastSave":
                            // Test re-entry safety: call stock SaveAll() once inside fast path!
                            if (reentered[0]++ == 0) {
                                ((ServerMap) margs[0]).SaveAll();
                            }
                            return null;
                        case "onChunkCache":
                            return null;
                        case "onNetZombie":
                            return knoxMarker;
                        case "onLosIndex":
                            return Boolean.TRUE;
                        case "onNearVehicle":
                            return Boolean.TRUE;
                        case "onSoundRelevance":
                            @SuppressWarnings("unchecked")
                            Set<Object> s = (Set<Object>) margs[2];
                            s.add("knox-sounding-vehicle");
                            return null;
                        default:
                            return null;
                    }
                });
        bridge.getField("testDelegate").set(null, delegate);

        // Exercise ALL 11 ByteBuddy-woven target methods!
        ServerMap sm = new ServerMap();
        sm.preupdate();
        sm.postupdate();
        sm.SaveAll(); // triggers fastSave + 1 safe re-entry to stock
        sm.SaveAll(); // triggers fastSave, stock skipped!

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

        Manager sndMgr = new Manager();
        Set<Object> relOut = new HashSet<>();
        sndMgr.getVehiclesRelevantToConnection(new Connection(), relOut);

        // Assert ALL 11 patches executed through Knox and skipped stock!
        check(ServerMap.STOCK_PRE.get() == 1 && ServerMap.STOCK_POST.get() == 1, "preupdate/postupdate stock must still run around advice");
        check(ServerMap.STOCK_SAVE_ALL.get() == 1, "FastSave re-entry ran stock once and skipped second call, got " + ServerMap.STOCK_SAVE_ALL.get());
        check(NetworkZombiePacker.STOCK_POSTUPDATE.get() == 0, "ParallelPacker must skip stock postupdate");
        check(NetworkZombieVariables.STOCK_SET_FLAGS.get() == 0, "FastZombieFlags must skip stock");
        check(IsoZombie.STOCK_WALK_SPEED.get() == 0, "FastZombieWalkSpeed must skip stock");
        check(IsoChunk.STOCK_SAVE_LOADED.get() == 0, "ChunkCache must skip stock");
        check(NetworkZombieList.STOCK_GET.get() == 0 && gotNz == knoxMarker, "NetZombieIndex must skip stock & return Knox marker");
        check(ServerLOS.STOCK_IS_COULD_SEE.get() == 0 && losRet, "LosIndex must skip stock & return true");
        check(IsoPlayer.STOCK_NEAR_VEHICLE.get() == 0 && nearVehRet, "NearVehicle must skip stock & return true");
        check(Manager.STOCK_RELEVANT.get() == 0 && relOut.contains("knox-sounding-vehicle"), "SoundRelevance must skip stock & populate out");

        // Negative control: turn off ParallelPacker and NetZombieIndex, verify stock executes!
        bridge.getField("parallelPackerOn").setBoolean(null, false);
        bridge.getField("netZombieIndexOn").setBoolean(null, false);
        nzp.postupdate();
        NetworkZombieList.NetworkZombie stockNz = nzl.getNetworkZombie(conn);
        check(NetworkZombiePacker.STOCK_POSTUPDATE.get() == 1, "negative control: ParallelPacker off must run stock");
        check(NetworkZombieList.STOCK_GET.get() == 1 && stockNz == NetworkZombieList.STOCK_MARKER,
                "negative control: NetZombieIndex off must run stock & return stock marker");

        // Verify 1 Hz telemetry live.json was emitted by ZombieBuddy tick hook!
        if (liveJson != null) {
            check(Files.exists(liveJson), "expected KNOX_ZB_LIVE_JSON file to exist: " + liveJson);
            String body = Files.readString(liveJson);
            check(body.contains("\"loader\":\"zombiebuddy\"") && body.contains("\"ticks\":1"),
                    "unexpected live.json contents: " + body);
        }

        System.out.println("ZB VERIFY STANDALONE PASS: 11/11 ByteBuddy patches active under ZombieBuddy 2.3.4 (zero libferric), re-entry safe, negative controls caught, live.json OK.");
    }
}
