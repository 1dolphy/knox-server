package knox.zb;

/**
 * ZombieBuddy pre-main entry point invoked before game classes are patched.
 */
public final class PreMain {
    private PreMain() {}

    public static void premain(String args) {
        KnoxZbBridge.init();
    }
}
