import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import zombie.characters.BodyDamage.BodyPartType;
import zombie.characters.NetworkZombieVariables;
import zombie.iso.SpriteDetails.IsoFlagType;
import zombie.network.NetworkVariables;
import zombie.network.PacketTypes;
import zombie.network.packets.character.ZombiePacket;

/**
 * Clean-room Project Zomboid 42.22.2 data table extractor (Phase 2, Gates G2.1 & G2.2).
 *
 * <p>Reads canonical protocol and world enum tables directly from the local signed
 * {@code projectzomboid.jar} via reflection/enum introspection and writes deterministic,
 * sorted JSON tables to {@code generated/42.22.2/}. Running twice produces byte-identical output.
 */
public final class PzDatagen {
    private static String esc(String s) {
        if (s == null) return "null";
        StringBuilder sb = new StringBuilder(s.length() + 2);
        sb.append('"');
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            switch (c) {
                case '"' -> sb.append("\\\"");
                case '\\' -> sb.append("\\\\");
                case '\n' -> sb.append("\\n");
                case '\r' -> sb.append("\\r");
                case '\t' -> sb.append("\\t");
                default -> sb.append(c);
            }
        }
        sb.append('"');
        return sb.toString();
    }

    private static void writeFile(Path path, String content) throws IOException {
        Files.createDirectories(path.getParent());
        Files.writeString(path, content, StandardCharsets.UTF_8);
    }

    private static String dumpPacketTypes() {
        PacketTypes.PacketType[] all = PacketTypes.PacketType.values();
        StringBuilder sb = new StringBuilder(32_768);
        sb.append("{\n  \"version\": \"42.22.2\",\n  \"count\": ").append(all.length).append(",\n  \"packets\": [\n");
        for (int i = 0; i < all.length; i++) {
            PacketTypes.PacketType pt = all[i];
            String handler = pt.handler != null ? pt.handler.getName() : null;
            String cap = pt.requiredCapability != null ? pt.requiredCapability.name() : null;
            sb.append("    {")
              .append("\"id\": ").append(pt.getId())
              .append(", \"name\": ").append(esc(pt.name()))
              .append(", \"priority\": ").append(pt.packetPriority)
              .append(", \"reliability\": ").append(pt.packetReliability)
              .append(", \"channel\": ").append(pt.orderingChannel)
              .append(", \"handling\": ").append(pt.handlingType)
              .append(", \"cached\": ").append(pt.isCached)
              .append(", \"capability\": ").append(esc(cap))
              .append(", \"handler\": ").append(esc(handler))
              .append(i + 1 < all.length ? "},\n" : "}\n");
        }
        sb.append("  ]\n}\n");
        return sb.toString();
    }

    private static String dumpNetworkVariables() {
        NetworkVariables.WalkType[] walks = NetworkVariables.WalkType.values();
        NetworkVariables.ZombieState[] zstates = NetworkVariables.ZombieState.values();
        NetworkZombieVariables.Flag[] zflags = NetworkZombieVariables.Flag.values();

        StringBuilder sb = new StringBuilder(8192);
        sb.append("{\n  \"version\": \"42.22.2\",\n");
        sb.append("  \"walk_types\": [\n");
        for (int i = 0; i < walks.length; i++) {
            sb.append("    {\"ordinal\": ").append(walks[i].ordinal())
              .append(", \"name\": ").append(esc(walks[i].name()))
              .append(", \"wire_string\": ").append(esc(walks[i].toString()))
              .append(i + 1 < walks.length ? "},\n" : "}\n");
        }
        sb.append("  ],\n  \"zombie_states\": [\n");
        for (int i = 0; i < zstates.length; i++) {
            sb.append("    {\"ordinal\": ").append(zstates[i].ordinal())
              .append(", \"name\": ").append(esc(zstates[i].name()))
              .append(", \"wire_string\": ").append(esc(zstates[i].toString()))
              .append(i + 1 < zstates.length ? "},\n" : "}\n");
        }
        sb.append("  ],\n  \"zombie_boolean_flags\": [\n");
        for (int i = 0; i < zflags.length; i++) {
            sb.append("    {\"ordinal\": ").append(zflags[i].ordinal())
              .append(", \"name\": ").append(esc(zflags[i].name()))
              .append(", \"mask\": ").append(zflags[i].flag() & 0xFFFF)
              .append(i + 1 < zflags.length ? "},\n" : "}\n");
        }
        sb.append("  ]\n}\n");
        return sb.toString();
    }

    private static String dumpIsoFlags() {
        IsoFlagType[] flags = IsoFlagType.values();
        StringBuilder sb = new StringBuilder(16_384);
        sb.append("{\n  \"version\": \"42.22.2\",\n  \"count\": ").append(flags.length).append(",\n  \"flags\": [\n");
        for (int i = 0; i < flags.length; i++) {
            sb.append("    {\"ordinal\": ").append(flags[i].ordinal())
              .append(", \"index\": ").append(flags[i].index())
              .append(", \"name\": ").append(esc(flags[i].name()))
              .append(i + 1 < flags.length ? "},\n" : "}\n");
        }
        sb.append("  ]\n}\n");
        return sb.toString();
    }

    private static String dumpCharacterEnums() {
        BodyPartType[] parts = BodyPartType.values();
        StringBuilder sb = new StringBuilder(8192);
        sb.append("{\n  \"version\": \"42.22.2\",\n  \"body_parts\": [\n");
        for (int i = 0; i < parts.length; i++) {
            sb.append("    {\"ordinal\": ").append(parts[i].ordinal())
              .append(", \"name\": ").append(esc(parts[i].name()))
              .append(i + 1 < parts.length ? "},\n" : "}\n");
        }
        sb.append("  ]\n}\n");
        return sb.toString();
    }

    private static String dumpConstants() {
        ZombiePacket zp = new ZombiePacket();
        return "{\n"
                + "  \"version\": \"42.22.2\",\n"
                + "  \"chunks_per_width\": 8,\n"
                + "  \"server_los_pd_size_squares\": 96,\n"
                + "  \"loaded_areas_max\": 64,\n"
                + "  \"zombie_packet_size_bytes\": " + zp.getPacketSizeBytes() + ",\n"
                + "  \"packet_type_count\": " + PacketTypes.PacketType.values().length + ",\n"
                + "  \"iso_flag_count\": " + IsoFlagType.values().length + ",\n"
                + "  \"walk_type_count\": " + NetworkVariables.WalkType.values().length + ",\n"
                + "  \"zombie_state_count\": " + NetworkVariables.ZombieState.values().length + ",\n"
                + "  \"zombie_flag_count\": " + NetworkZombieVariables.Flag.values().length + ",\n"
                + "  \"body_part_count\": " + BodyPartType.values().length + "\n"
                + "}\n";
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
        Path outDir = Path.of(args.length > 0 ? args[0] : "generated/42.22.2");
        writeFile(outDir.resolve("packet_types.json"), dumpPacketTypes());
        writeFile(outDir.resolve("network_variables.json"), dumpNetworkVariables());
        writeFile(outDir.resolve("iso_flags.json"), dumpIsoFlags());
        writeFile(outDir.resolve("character_enums.json"), dumpCharacterEnums());
        writeFile(outDir.resolve("constants.json"), dumpConstants());
        System.out.printf(
                "PzDatagen OK -> %s (%d packets, %d iso_flags, %d walk_types, %d zombie_states, %d zombie_flags, %d body_parts)%n",
                outDir,
                PacketTypes.PacketType.values().length,
                IsoFlagType.values().length,
                NetworkVariables.WalkType.values().length,
                NetworkVariables.ZombieState.values().length,
                NetworkZombieVariables.Flag.values().length,
                BodyPartType.values().length);
    }
}
