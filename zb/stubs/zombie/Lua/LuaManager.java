package zombie.Lua;

import java.lang.reflect.Method;
import java.lang.reflect.Type;
import se.krka.kahlua.j2se.J2SEPlatform;
import se.krka.kahlua.vm.KahluaTable;

public class LuaManager {
    public static Exposer exposer = null;
    public static KahluaTable env = null;
    public static J2SEPlatform platform = null;

    public static class Exposer {
        public void setExposed(Class<?> c) {}
        public void exposeLikeJavaRecursively(Type t, KahluaTable env) {}
        public void exposeGlobalFunctions(Object o) {}
        public void exposeGlobalClassFunction(KahluaTable env, Class<?> c, Method m, String name) {}
        public void exposeMethod(Class<?> c, Method m, String name, KahluaTable env) {}
    }
}
