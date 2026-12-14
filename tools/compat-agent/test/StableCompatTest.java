import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

/**
 * Regression test for ShowBox v17: "Class com.lagradost.cloudstream3.plugins.Plugin does not have
 * member field 'int $stable'". A Compose-compiled subclass initialises {@code $stable} from its
 * parent's field; our API classes have none. Generates such subclasses (as the Compose compiler
 * does) and loads them. Run with -javaagent:kasmayanstream-compat.jar; without it the first case
 * throws NoSuchFieldError, which is the bug.
 */
public class StableCompatTest {
    static int failed = 0;

    /** Parent with a Compose-style field, value 4. */
    public static class WithStable {
        public static final int $stable = 4;
    }

    static void check(boolean ok, String what) {
        System.out.println((ok ? "PASS " : "FAIL ") + what);
        if (!ok) failed++;
    }

    /** {@code class name extends parent { public static final int $stable = parent.$stable; }} */
    static byte[] child(String name, String parent) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V1_8, Opcodes.ACC_PUBLIC, name, null, parent, null);
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC | Opcodes.ACC_FINAL, "$stable", "I", null, null).visitEnd();
        MethodVisitor m = cw.visitMethod(Opcodes.ACC_STATIC, "<clinit>", "()V", null, null);
        m.visitCode();
        m.visitFieldInsn(Opcodes.GETSTATIC, parent, "$stable", "I");
        m.visitFieldInsn(Opcodes.PUTSTATIC, name, "$stable", "I");
        m.visitInsn(Opcodes.RETURN);
        m.visitMaxs(0, 0);
        m.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    static int stableOf(String name, String parent) throws Exception {
        byte[] b = child(name, parent);
        ClassLoader l = new ClassLoader(StableCompatTest.class.getClassLoader()) {
            @Override
            protected Class<?> findClass(String n) throws ClassNotFoundException {
                if (n.equals(name)) return defineClass(n, b, 0, b.length);
                throw new ClassNotFoundException(n);
            }
        };
        return Class.forName(name, true, l).getField("$stable").getInt(null);
    }

    public static void main(String[] a) {
        try {
            check(stableOf("ChildOfPlain", "StableCompatTest") == 0, "parent without $stable -> 0");
        } catch (Throwable t) {
            check(false, "parent without $stable: " + t);
        }
        try {
            check(stableOf("ChildOfStable", "StableCompatTest$WithStable") == 4, "parent with $stable keeps its value");
        } catch (Throwable t) {
            check(false, "parent with $stable: " + t);
        }
        System.exit(failed == 0 ? 0 : 1);
    }
}
