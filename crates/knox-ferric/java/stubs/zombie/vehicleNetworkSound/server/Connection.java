package zombie.vehicleNetworkSound.server;

/**
 * Compile-only stand-in for 42.22.2's package-private zombie.vehicleNetworkSound.server.Connection,
 * so knox.ferric.SoundRelevance can name the type in its method descriptor, which ferric's
 * redirect requires exactly. It is compiled to its own directory and put on javac's class path
 * ahead of the game jar. It is NEVER put in knox-ferric's jar: at run time the game's own class
 * is the one loaded. Nothing in it is used.
 */
public class Connection {
    private Connection() {}
}
