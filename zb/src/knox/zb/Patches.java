package knox.zb;

import java.util.zip.CRC32;
import me.zed_0xff.zombie_buddy.Patch;

/**
 * Complete, zero-allocation ZombieBuddy 2.3+ ByteBuddy patch suite for Knox Server (PZ 42.22.2).
 *
 * <p>All 17 nested {@code @Patch} classes live in {@code knox.zb} so ZombieBuddy's ClassGraph
 * scanner discovers every patch automatically when {@code javaPkgName=knox.zb} in
 * {@code 42/mod.info}. Every parameter uses exact public PZ 42.22.2 types (and
 * {@code @Patch.AllArguments} for {@code vehicleNetworkSound.server.Manager} so package-private
 * {@code Connection} is never referenced across packages).
 */
public final class Patches {
    private Patches() {}

    /** 1. Tick start + ChunkCache tick-boundary invalidation. */
    @Patch(className = "zombie.network.ServerMap", methodName = "preupdate")
    public static final class ServerMapPreupdatePatch {
        private ServerMapPreupdatePatch() {}

        @Patch.OnEnter
        public static void enter() {
            KnoxZbBridge.onPreupdate();
        }
    }

    /** 2. Tick end + ChunkCache tick-boundary invalidation + 1 Hz Mission Control telemetry. */
    @Patch(className = "zombie.network.ServerMap", methodName = "postupdate")
    public static final class ServerMapPostupdatePatch {
        private ServerMapPostupdatePatch() {}

        @Patch.OnExit
        public static void exit() {
            KnoxZbBridge.onPostupdate();
        }
    }

    /** 3. Wall 0p: Multi-core work-stealing NetworkZombiePacker + same-tick ZombiePacket Wire Arena. */
    @Patch(className = "zombie.popman.NetworkZombiePacker", methodName = "postupdate")
    public static final class ParallelPackerPatch {
        private ParallelPackerPatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(@Patch.This Object self) {
            return KnoxZbBridge.enterParallelPacker(self);
        }
    }

    /** 4. Wall 0q-a: Zero-allocation, state-guarded NetworkZombieVariables.setBooleanVariables. */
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

    /** 5. Wall 0q-b: O(1) identity-cached IsoZombie.setSpeedTypeFromWalkType. */
    @Patch(className = "zombie.characters.IsoZombie", methodName = "setSpeedTypeFromWalkType")
    public static final class FastZombieWalkSpeedPatch {
        private FastZombieWalkSpeedPatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(@Patch.This Object self) {
            return KnoxZbBridge.enterFastZombieWalk(self);
        }
    }

    /** 6. Wall 0o: Warm 16-core work-stealing ServerMap.SaveAll with zero-latency CountDownLatch. */
    @Patch(className = "zombie.network.ServerMap", methodName = "SaveAll")
    public static final class FastSavePatch {
        private FastSavePatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(@Patch.This Object self) {
            return KnoxZbBridge.enterFastSave(self);
        }
    }

    /** 7. Wall 0n: Same-tick serialized chunk download cache (IsoChunk.SaveLoadedChunk). */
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

    /** 8. Wall 0l: O(1) NetworkZombieList.getNetworkZombie lookup (401 ns -> 8 ns, zero-alloc). */
    @Patch(className = "zombie.popman.NetworkZombieList", methodName = "getNetworkZombie")
    public static final class NetZombieIndexPatch {
        private NetZombieIndexPatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(
                @Patch.This Object self,
                @Patch.Argument(0) zombie.network.IConnection conn,
                @Patch.Local("result") Object result) {
            result = KnoxZbBridge.enterNetZombie(self, conn);
            return result != KnoxZbBridge.NOT_HANDLED;
        }

        @Patch.OnExit
        public static void exit(
                @Patch.Local("result") Object result,
                @Patch.Return(readOnly = false) zombie.popman.NetworkZombieList.NetworkZombie ret) {
            if (result != KnoxZbBridge.NOT_HANDLED) {
                ret = (zombie.popman.NetworkZombieList.NetworkZombie) result;
            }
        }
    }

    /** 9. Wall 0m: O(1) ServerLOS.isCouldSee player index (zero-alloc primitive encoding). */
    @Patch(className = "zombie.network.ServerLOS", methodName = "isCouldSee")
    public static final class LosIndexPatch {
        private LosIndexPatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(
                @Patch.This Object self,
                @Patch.Argument(0) zombie.characters.IsoPlayer player,
                @Patch.Argument(1) zombie.iso.IsoGridSquare sq,
                @Patch.Local("res") int res) {
            res = KnoxZbBridge.enterLosIndex(self, player, sq);
            return res != 0;
        }

        @Patch.OnExit
        public static void exit(
                @Patch.Local("res") int res,
                @Patch.Return(readOnly = false) boolean ret) {
            if (res != 0) {
                ret = (res == 2);
            }
        }
    }

    /** 10. Wall 0k: Spatial-grid IsoGameCharacter.checkIsNearVehicle (player fast path, zero-alloc). */
    @Patch(className = "zombie.characters.IsoGameCharacter", methodName = "checkIsNearVehicle")
    public static final class NearVehiclePatch {
        private NearVehiclePatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(
                @Patch.This Object self,
                @Patch.Local("res") int res) {
            res = KnoxZbBridge.enterNearVehicle(self);
            return res != 0;
        }

        @Patch.OnExit
        public static void exit(
                @Patch.Local("res") int res,
                @Patch.Return(readOnly = false) boolean ret) {
            if (res != 0) {
                ret = (res == 2);
            }
        }
    }

    /**
     * 11. Wall 0j: Sounding-vehicle-only filter in vehicleNetworkSound.server.Manager.
     * Uses {@code @Patch.AllArguments} so package-private {@code Connection} is never referenced
     * directly from {@code knox.zb} (avoids {@code IllegalAccessError} on real PZ 42.22.2).
     */
    @Patch(
            className = "zombie.vehicleNetworkSound.server.Manager",
            methodName = "getVehiclesRelevantToConnection")
    public static final class SoundRelevancePatch {
        private SoundRelevancePatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(
                @Patch.This Object self,
                @Patch.AllArguments Object[] args) {
            return KnoxZbBridge.enterSoundRelevance(self, args);
        }
    }

    /** 12–17. Adaptive Login Admission Queue (16..32 dynamic slots) on zombie.network.LoginQueue. */
    @Patch(className = "zombie.network.LoginQueue", methodName = "receiveServerLoginQueueRequest")
    public static final class AdmissionRequestPatch {
        private AdmissionRequestPatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(@Patch.Argument(0) zombie.core.raknet.UdpConnection conn) {
            return KnoxZbBridge.enterAdmissionReq(conn);
        }
    }

    @Patch(className = "zombie.network.LoginQueue", methodName = "receiveLoginQueueDone")
    public static final class AdmissionDonePatch {
        private AdmissionDonePatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(
                @Patch.Argument(0) long loadMs,
                @Patch.Argument(1) zombie.core.raknet.UdpConnection conn) {
            return KnoxZbBridge.enterAdmissionDone(loadMs, conn);
        }
    }

    @Patch(className = "zombie.network.LoginQueue", methodName = "update")
    public static final class AdmissionUpdatePatch {
        private AdmissionUpdatePatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter() {
            return KnoxZbBridge.enterAdmissionUpdate();
        }
    }

    @Patch(className = "zombie.network.LoginQueue", methodName = "isInTheQueue")
    public static final class AdmissionIsInQueuePatch {
        private AdmissionIsInQueuePatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(
                @Patch.Argument(0) zombie.core.raknet.UdpConnection conn,
                @Patch.Local("res") int res) {
            res = KnoxZbBridge.enterAdmissionIsInQueue(conn);
            return res != 0;
        }

        @Patch.OnExit
        public static void exit(
                @Patch.Local("res") int res,
                @Patch.Return(readOnly = false) boolean ret) {
            if (res != 0) {
                ret = (res == 2);
            }
        }
    }

    @Patch(className = "zombie.network.LoginQueue", methodName = "disconnect")
    public static final class AdmissionDisconnectPatch {
        private AdmissionDisconnectPatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(@Patch.Argument(0) zombie.core.raknet.UdpConnection conn) {
            return KnoxZbBridge.enterAdmissionDisconnect(conn);
        }
    }

    @Patch(className = "zombie.network.LoginQueue", methodName = "getCountPlayers")
    public static final class AdmissionCountPatch {
        private AdmissionCountPatch() {}

        @Patch.OnEnter(skipOn = true)
        public static boolean enter(@Patch.Local("cnt") int cnt) {
            cnt = KnoxZbBridge.enterAdmissionCount();
            return cnt != KnoxZbBridge.INT_NOT_HANDLED;
        }

        @Patch.OnExit
        public static void exit(
                @Patch.Local("cnt") int cnt,
                @Patch.Return(readOnly = false) int ret) {
            if (cnt != KnoxZbBridge.INT_NOT_HANDLED) {
                ret = cnt;
            }
        }
    }
}
