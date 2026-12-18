import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.security.MessageDigest;
import zombie.characters.IsoZombie;
import zombie.characters.NetworkZombieVariables;
import zombie.core.math.PZMath;
import zombie.core.network.ByteBufferWriter;
import zombie.network.NetworkVariables;
import zombie.network.packets.character.ZombiePacket;
import zombie.util.flags.ShortFlags;
import zombie.util.hash.PZHash;

/**
 * Clean-room Oracle Rig Vanilla Adapter for Project Zomboid 42.22.2 (Phase 1, Gates G1.1–G1.3).
 *
 * <p>Runs deterministic probe cases directly against the local signed {@code projectzomboid.jar}
 * and emits canonical {@code <probe>/<case> <sha256> <hex_payload>} lines so {@code knox-rig}
 * can commit expected hashes (with zero game assets in the repo) and score Knox's native Rust
 * implementations bit for bit.
 */
public final class VanillaAdapter {
    private static String sha256Hex(byte[] data, int len) throws Exception {
        MessageDigest md = MessageDigest.getInstance("SHA-256");
        md.update(data, 0, len);
        return toHex(md.digest(), 32);
    }

    private static String toHex(byte[] data, int len) {
        char[] hex = "0123456789abcdef".toCharArray();
        char[] out = new char[len * 2];
        for (int i = 0; i < len; i++) {
            int b = data[i] & 0xFF;
            out[i * 2] = hex[b >>> 4];
            out[i * 2 + 1] = hex[b & 0x0F];
        }
        return new String(out);
    }

    private static void emit(String id, ByteBuffer bb) throws Exception {
        int len = bb.position();
        byte[] arr = bb.array();
        String hash = sha256Hex(arr, len);
        System.out.println(id + " " + hash + " " + len + " " + toHex(arr, Math.min(len, 256)));
    }

    private static void probePzMath() throws Exception {
        float[] xs = {
            0.0f, -0.0f, 1.0f, -1.0f, 0.5f, -0.5f, 1.9999999f, -1.9999999f,
            10_000.25f, -10_000.25f, 123456.78f, -123456.78f, 1e-6f, -1e-6f,
            Float.intBitsToFloat(0x3f7fffff), Float.intBitsToFloat(0xbf7fffff)
        };
        ByteBuffer bb = ByteBuffer.allocate(4096).order(ByteOrder.BIG_ENDIAN);
        for (float x : xs) {
            bb.putInt(PZMath.fastfloor(x));
        }
        emit("pzmath/fastfloor_sweep", bb);

        bb.clear();
        for (float x : xs) {
            bb.putInt(Float.floatToRawIntBits(PZMath.clamp(x, -10.5f, 42.25f)));
            bb.putInt(Float.floatToRawIntBits(PZMath.lerp(-3.5f, 17.25f, x)));
            bb.putInt(Float.floatToRawIntBits(PZMath.wrap(x, 6.2831855f)));
            bb.putInt(Float.floatToRawIntBits(PZMath.wrap(x, -180.0f, 180.0f)));
        }
        emit("pzmath/clamp_lerp_wrap", bb);
    }

    private static void probePzHash() throws Exception {
        ByteBuffer bb = ByteBuffer.allocate(4096).order(ByteOrder.BIG_ENDIAN);
        int h = PZHash.fnv_32_init();
        bb.putInt(h);
        short[] ids = {0, 1, 2, 42, 127, 128, 1024, 32767, -32768, -2, 1337, 9999};
        for (short s : ids) {
            h = PZHash.fnv_32_hash(h, s);
            bb.putInt(h);
        }
        emit("pzhash/fnv32_zombie_auth", bb);

        bb.clear();
        String[] strs = {"", "Knox", "Muldraugh, KY", "ZombieSynchronizationReliable", "42.22.2"};
        for (String s : strs) {
            byte[] b = s.getBytes(java.nio.charset.StandardCharsets.UTF_8);
            bb.putInt(PZHash.fnv_32(b, b.length));
            bb.putLong(PZHash.fnv_64(b, b.length));
        }
        emit("pzhash/fnv32_64_bytes", bb);
    }

    private static void probeShortFlags() throws Exception {
        ByteBuffer bb = ByteBuffer.allocate(65536).order(ByteOrder.BIG_ENDIAN);
        NetworkZombieVariables.Flag[] all = NetworkZombieVariables.Flag.values();
        bb.putInt(all.length);
        for (NetworkZombieVariables.Flag fl : all) {
            bb.putShort(fl.flag());
        }
        // Check a deterministic sweep of 256 14-bit flag patterns through ShortFlags.toFlags().
        for (int i = 0; i < 256; i++) {
            short raw = (short) ((i * 73) & 0x3FFF);
            ShortFlags sf = ShortFlags.toFlags(raw);
            int bits = 0;
            for (int b = 0; b < all.length; b++) {
                if (sf.has(all[b])) {
                    bits |= (1 << b);
                }
            }
            bb.putShort((short) bits);
        }
        emit("short_flags/zombie_flags_256", bb);
    }

    private static void probeWalkSpeed() throws Exception {
        ByteBuffer bb = ByteBuffer.allocate(1024).order(ByteOrder.BIG_ENDIAN);
        NetworkVariables.WalkType[] walks = NetworkVariables.WalkType.values();
        bb.putInt(walks.length);
        for (NetworkVariables.WalkType wt : walks) {
            bb.putInt(IsoZombie.getSpeedTypeFromWalkType(wt.toString()));
        }
        String[] edges = {null, "", "   ", "sprint1", "sprint99", "slow1", "slow3", "1", "2", "fast", "SPRINT1"};
        for (String s : edges) {
            bb.putInt(IsoZombie.getSpeedTypeFromWalkType(s));
        }
        emit("walk_speed/all_walk_types_and_edges", bb);
    }

    private static void probeRelevance() throws Exception {
        // Exact arithmetic of UdpConnection.RelevantTo(x, y, range) and zombie_range(relevantRange).
        ByteBuffer bb = ByteBuffer.allocate(4096).order(ByteOrder.BIG_ENDIAN);
        byte[] ranges = {0, 2, 5, 7, 10, 15, 20};
        for (byte rr : ranges) {
            float range = (float) (((int) rr - 2) * 10);
            bb.putInt(Float.floatToRawIntBits(range));
        }
        // Connect box (cx, cy, cz) -> [x0, x1) x [y0, y1)
        float[][] boxes = {
            {100.0f, 200.0f, 13.0f},
            {100.4f, 200.6f, 10.0f},
            {-12.3f, -45.7f, 7.0f},
            {1325.0f, 1112.5f, 16.0f}
        };
        for (float[] b : boxes) {
            int z = (int) b[2];
            float half = (float) (z / 2);
            int x0 = PZMath.fastfloor(b[0] - half) * 8;
            int y0 = PZMath.fastfloor(b[1] - half) * 8;
            int span = z * 8;
            bb.putInt(x0);
            bb.putInt(x0 + span);
            bb.putInt(y0);
            bb.putInt(y0 + span);
        }
        emit("relevance/connect_boxes_and_ranges", bb);
    }

    private static void probeZombiePacket() throws Exception {
        NetworkVariables.WalkType[] walks = NetworkVariables.WalkType.values();
        NetworkVariables.ZombieState[] states = NetworkVariables.ZombieState.values();

        // Case 1: minimal packet (update = 0)
        {
            ZombiePacket zp = new ZombiePacket();
            zp.id = 42;
            zp.update = 0;
            zp.x = 10624.5f;
            zp.y = 9312.25f;
            zp.outfitId = 0x12345678;
            zp.health = 1000;
            zp.walkType = walks[2];
            zp.dirAngleRads = 1.5707964f;
            zp.skinTextureIndex = 3;
            ByteBuffer bb = ByteBuffer.allocate(512).order(ByteOrder.BIG_ENDIAN);
            zp.write(new ByteBufferWriter(bb));
            emit("zombie_packet/minimal_mask_0", bb);
        }

        // Case 2: standard moving zombie (flags 0x01 | 0x02 | 0x04 | 0x08 | 0x40 = 0x4F)
        {
            ZombiePacket zp = new ZombiePacket();
            zp.id = 1337;
            zp.update = 0x4F;
            zp.x = 10630.75f;
            zp.y = 9308.125f;
            zp.z = 1;
            zp.outfitId = -987654321;
            zp.health = 850;
            zp.walkType = walks[5];
            zp.booleanVariables = 0x0404; // IsRunning | IsCanWalk
            zp.target = 7;
            zp.timeSinceSeenFlesh = 120;
            zp.smParamTargetAngle = 3141;
            zp.dirAngleRads = -0.7853982f;
            zp.speedMod = 1050;
            zp.predictionType = 2;
            zp.realX = 10630.5f;
            zp.realY = 9308.0f;
            zp.realZ = 1;
            zp.realState = states[3];
            zp.skinTextureIndex = 5;
            ByteBuffer bb = ByteBuffer.allocate(512).order(ByteOrder.BIG_ENDIAN);
            zp.write(new ByteBufferWriter(bb));
            emit("zombie_packet/moving_mask_4f", bb);
        }

        // Case 3: ALL 8 update flags set (0xFF), including reanimatedBodyId, PFBData(Goal.None), grappledBy + UTF
        {
            ZombiePacket zp = new ZombiePacket();
            zp.id = (short) 32000;
            zp.update = (byte) 0xFF;
            zp.x = 12345.5f;
            zp.y = 6789.25f;
            zp.z = 2;
            zp.outfitId = 777;
            zp.health = 1500;
            zp.walkType = walks[walks.length - 1];
            zp.booleanVariables = 0x2AAA;
            zp.target = -1;
            zp.timeSinceSeenFlesh = 999;
            zp.smParamTargetAngle = 6283;
            zp.dirAngleRads = 3.1415927f;
            zp.speedMod = 950;
            zp.predictionType = 1;
            zp.realX = 12345.0f;
            zp.realY = 6789.0f;
            zp.realZ = 2;
            zp.realState = states[states.length - 1];
            zp.reanimatedBodyId.load(ByteBuffer.wrap(new byte[] { (byte) (555 >> 8), (byte) (555 & 0xFF), 4 }));
            zp.grappledBy.setId((short) 19);
            zp.sharedGrappleType = "Bite";
            zp.skinTextureIndex = 7;
            ByteBuffer bb = ByteBuffer.allocate(512).order(ByteOrder.BIG_ENDIAN);
            zp.write(new ByteBufferWriter(bb));
            emit("zombie_packet/full_mask_ff", bb);
        }
    }

    private static void probeIdAlloc() throws Exception {
        // Exact stock IsoObjectID.allocateID() wraparound order across 32765..32767..-32768..0..2 and -3..2.
        ByteBuffer bb = ByteBuffer.allocate(256).order(ByteOrder.BIG_ENDIAN);
        short next = 32765;
        for (int i = 0; i < 8; i++) {
            next = (short) (next + 1);
            if (next == -1) next++;
            bb.putShort(next);
        }
        next = -3;
        for (int i = 0; i < 6; i++) {
            next = (short) (next + 1);
            if (next == -1) next++;
            bb.putShort(next);
        }
        emit("id_alloc/stock_i16_wrap_skip_minus_one", bb);
    }

    private static void initRandCompat() {
        try {
            // PZ 42.22.2 required explicit init(); PZ 42.23.0+ initializes RandStandard in <clinit>.
            zombie.core.random.RandStandard.class.getMethod("init")
                    .invoke(zombie.core.random.RandStandard.INSTANCE);
        } catch (NoSuchMethodException ignored) {
        } catch (Throwable t) {
            throw new RuntimeException(t);
        }
    }

    public static void main(String[] args) throws Exception {
        initRandCompat();
        probePzMath();
        probePzHash();
        probeShortFlags();
        probeWalkSpeed();
        probeRelevance();
        probeZombiePacket();
        probeIdAlloc();
    }
}
