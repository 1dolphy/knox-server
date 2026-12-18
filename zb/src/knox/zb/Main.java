package knox.zb;

/**
 * ZombieBuddy main entry point invoked when mod patches are applied.
 */
public final class Main {
    private Main() {}

    public static void main(String[] args) {
        KnoxZbBridge.init();
    }
}
