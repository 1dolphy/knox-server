package knox.zb;

import java.util.Set;
import java.util.zip.CRC32;
import me.zed_0xff.zombie_buddy.Patch;

/**
 * Complete ZombieBuddy 2.3+ ByteBuddy patch suite for Knox Server (Project Zomboid 42.22.2).
 *
 * <p>All nested {@code @Patch} classes live in {@code knox.zb} so ZombieBuddy's ClassGraph scanner
 * discovers every patch automatically when {@code javaPkgName=knox.zb} in {@code 42/mod.info}.
 * Parameter types match exact PZ 42.22.2 descriptors so ZombieBuddy's
 * {@code ElementMatchers.takesArguments(Class[])} binds every overloaded method unambiguously.
 */
public final class Patches {
    private Patches() {}

    /** Tick start + ChunkCache tick-boundary invalidation. */
    @Patch(className = "zombie.network.ServerMap", methodName = "preupdate")
    public static final class ServerMapPreupdatePatch {
        private ServerMapPreupdatePatch() {}

        @Patch.OnEnter
        public static void enter() {
            KnoxZbBridge.onPreupdate();
        }
    }

    /** Tick end + ChunkCache tick-boundary invalidation + 1 Hz Mission Control telemetry. */
    @Patch(className = "zombie.network.ServerMap", methodName = "postupdate")
    public static final class ServerMapPostupdatePatch {
        private ServerMapPostupdatePatch() {}

        @Patch.OnExit
        public static void exit() {
            KnoxZbBridge.onPostupdate();
        }
    }

    /** Wall 0p: Multi-core work-stealing NetworkZombiePacker + same-tick ZombiePacket Wire Arena. */
    @Patch(className = "zombie.popman.NetworkZombiePacker", methodName = "postupdate")
    public static final class ParallelPackerPatch {
        private ParallelPackerPatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(@Patch.This Object self) {
            return KnoxZbBridge.enterParallelPacker(self);
        }
    }

    /** Wall 0q-a: Zero-allocation, state-guarded NetworkZombieVariables.setBooleanVariables. */
    @Patch(className = "zombie.characters.NetworkZombieVariables", methodName = "setBooleanVariables")
    public static final class FastZombieFlagsPatch {
        private FastZombieFlagsPatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(
                @Patch.Argument(0) zombie.characters.IsoZombie zombie,
                @Patch.Argument(1) short rawFlags) {
            return KnoxZbBridge.enterFastZombieFlags(zombie, rawFlags);
        }
    }

    /** Wall 0q-b: O(1) identity-cached IsoZombie.setSpeedTypeFromWalkType. */
    @Patch(className = "zombie.characters.IsoZombie", methodName = "setSpeedTypeFromWalkType")
    public static final class FastZombieWalkSpeedPatch {
        private FastZombieWalkSpeedPatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(@Patch.This Object self) {
            return KnoxZbBridge.enterFastZombieWalk(self);
        }
    }

    /** Wall 0o: Warm 16-core work-stealing ServerMap.SaveAll with zero-latency CountDownLatch. */
    @Patch(className = "zombie.network.ServerMap", methodName = "SaveAll")
    public static final class FastSavePatch {
        private FastSavePatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(@Patch.This Object self) {
            return KnoxZbBridge.enterFastSave(self);
        }
    }

    /** Wall 0n: Same-tick serialized chunk download cache (IsoChunk.SaveLoadedChunk). */
    @Patch(className = "zombie.iso.IsoChunk", methodName = "SaveLoadedChunk")
    public static final class ChunkCachePatch {
        private ChunkCachePatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(
                @Patch.This Object self,
                @Patch.Argument(0) zombie.network.ClientChunkRequest.Chunk req,
                @Patch.Argument(1) CRC32 crc) {
            return KnoxZbBridge.enterChunkCache(self, req, crc);
        }
    }

    /** Wall 0l: O(1) NetworkZombieList.getNetworkZombie lookup (401 ns -> 8 ns). */
    @Patch(className = "zombie.popman.NetworkZombieList", methodName = "getNetworkZombie")
    public static final class NetZombieIndexPatch {
        private NetZombieIndexPatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(
                @Patch.This Object self,
                @Patch.Argument(0) zombie.network.IConnection conn,
                @Patch.Local("skipped") boolean skipped,
                @Patch.Local("result") Object result) {
            boolean[] handled = new boolean[1];
            result = KnoxZbBridge.enterNetZombie(self, conn, handled);
            skipped = handled[0];
            return skipped;
        }

        @Patch.OnExit
        public static void exit(
                @Patch.Local("skipped") boolean skipped,
                @Patch.Local("result") Object result,
                @Patch.Return(readOnly = false) zombie.popman.NetworkZombieList.NetworkZombie ret) {
            if (skipped) {
                ret = (zombie.popman.NetworkZombieList.NetworkZombie) result;
            }
        }
    }

    /** Wall 0m: O(1) ServerLOS.isCouldSee player index. */
    @Patch(className = "zombie.network.ServerLOS", methodName = "isCouldSee")
    public static final class LosIndexPatch {
        private LosIndexPatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(
                @Patch.This Object self,
                @Patch.Argument(0) zombie.characters.IsoPlayer player,
                @Patch.Argument(1) zombie.iso.IsoGridSquare sq,
                @Patch.Local("skipped") boolean skipped,
                @Patch.Local("val") boolean val) {
            boolean[] out = new boolean[1];
            skipped = KnoxZbBridge.enterLosIndex(self, player, sq, out);
            val = out[0];
            return skipped;
        }

        @Patch.OnExit
        public static void exit(
                @Patch.Local("skipped") boolean skipped,
                @Patch.Local("val") boolean val,
                @Patch.Return(readOnly = false) boolean ret) {
            if (skipped) {
                ret = val;
            }
        }
    }

    /** Wall 0k: Spatial-grid IsoPlayer.checkIsNearVehicle. */
    @Patch(className = "zombie.characters.IsoPlayer", methodName = "checkIsNearVehicle")
    public static final class NearVehiclePatch {
        private NearVehiclePatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(
                @Patch.This Object self,
                @Patch.Local("skipped") boolean skipped,
                @Patch.Local("val") boolean val) {
            boolean[] out = new boolean[1];
            skipped = KnoxZbBridge.enterNearVehicle(self, out);
            val = out[0];
            return skipped;
        }

        @Patch.OnExit
        public static void exit(
                @Patch.Local("skipped") boolean skipped,
                @Patch.Local("val") boolean val,
                @Patch.Return(readOnly = false) boolean ret) {
            if (skipped) {
                ret = val;
            }
        }
    }

    /** Wall 0j: Sounding-vehicle-only filter in vehicleNetworkSound.server.Manager. */
    @Patch(
            className = "zombie.vehicleNetworkSound.server.Manager",
            methodName = "getVehiclesRelevantToConnection")
    public static final class SoundRelevancePatch {
        private SoundRelevancePatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(
                @Patch.This Object self,
                @Patch.Argument(0) zombie.vehicleNetworkSound.server.Connection conn,
                @Patch.Argument(1) Set<?> out) {
            return KnoxZbBridge.enterSoundRelevance(self, conn, out);
        }
    }
}
