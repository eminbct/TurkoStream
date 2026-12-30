package kasmayanstream.compat;

import java.lang.instrument.ClassFileTransformer;
import java.lang.instrument.Instrumentation;
import java.nio.charset.StandardCharsets;
import java.security.ProtectionDomain;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;

/**
 * Redirects {@code Pattern.compile} calls in plugin and Kotlin library classes (not the JDK) to
 * {@link RegexRewrite}. The call keeps its descriptor, so stack and frames are unchanged.
 * Reads of another class's Compose {@code $stable} field go to {@link ComposeStable}
 * ({@code ldc Owner; invokestatic} has the same net stack effect as the {@code getstatic}).
 * The engine's {@code Mappers.link} answer gets the link's separate audio tracks ({@link AudioTracks}).
 * {@code Engine.execute} first asks {@link Settings} (native extension settings), and
 * {@code FilePreferences.persist} writes through {@link Settings#store} (no secrets on disk).
 * {@code Engine.loadLinks} collects into {@link LinkStream} lists, so the app hears of each link at once.
 */
public final class Agent implements ClassFileTransformer {
    private static final byte[] NEEDLE = "java/util/regex/Pattern".getBytes(StandardCharsets.ISO_8859_1);
    private static final byte[] STABLE = "$stable".getBytes(StandardCharsets.ISO_8859_1);
    private static final String PATTERN = "java/util/regex/Pattern";
    private static final String TARGET = "kasmayanstream/compat/RegexRewrite";
    private static final String LIB_API = "com/lagradost/cloudstream3/MainAPIKt";
    private static final String MAPPERS = "dev/akash/cs3engine/Mappers";
    private static final String LINK_DESC = "(Lcom/lagradost/cloudstream3/utils/ExtractorLink;)Ljava/util/Map;";
    private static final String ENGINE = "dev/akash/cs3engine/Engine";
    private static final String EXEC_DESC = "(Ljava/lang/String;Lcom/fasterxml/jackson/databind/JsonNode;Lkotlin/coroutines/Continuation;)Ljava/lang/Object;";
    private static final String LINKS_DESC = "(Lcom/lagradost/cloudstream3/MainAPI;Ljava/lang/String;JLjava/io/File;Lkotlin/coroutines/Continuation;)Ljava/lang/Object;";
    private static final String PREFS = "dev/akash/cs3engine/stubs/FilePreferences";
    private static final String DEX2JAR = "dev/akash/cs3engine/jvm/Dex2Jar";
    private static final String OKHTTP_BUILDER = "okhttp3/OkHttpClient$Builder";
    private static final String LENIENT_DESC = "(Lcom/fasterxml/jackson/databind/json/JsonMapper;)Lcom/fasterxml/jackson/databind/json/JsonMapper;";

    public static void premain(String args, Instrumentation inst) {
        inst.addTransformer(new Agent());
    }

    /** Engine third-party library prefixes that never need regex/Compose/$stable/engine hooks.
     *  Note: {@code kotlin/text/} is kept in scope so {@code kotlin.text.Regex} still rewrites plugin regexes,
     *  and {@code org/jsoup/} so the regexes jsoup compiles for plugins ({@code getElementsMatching*},
     *  {@code :matches}) do too (only its classes that reference {@code Pattern} are rewritten). */
    private static boolean skip(String name) {
        return name.startsWith("java/") || name.startsWith("jdk/") || name.startsWith("sun/")
                || name.startsWith("javax/") || name.startsWith("org/xml/") || name.startsWith("org/w3c/")
                || name.startsWith("org/ietf/") || name.startsWith("org/objectweb/")
                || name.startsWith("kasmayanstream/compat/")
                || name.startsWith("com/fasterxml/jackson/")
                || name.startsWith("com/google/gson/") || name.startsWith("com/google/protobuf/")
                || name.startsWith("com/googlecode/")
                || name.startsWith("okhttp3/") || name.startsWith("okio/")
                || name.startsWith("org/mozilla/")
                || name.startsWith("com/fleeksoft/") || name.startsWith("io/ktor/")
                || name.startsWith("org/slf4j/") || name.startsWith("kotlinx/")
                || name.startsWith("org/jetbrains/")
                || name.startsWith("android/") || name.startsWith("androidx/")
                || (name.startsWith("kotlin/") && !name.startsWith("kotlin/text/"));
    }

    @Override
    public byte[] transform(ClassLoader loader, String name, Class<?> cls, ProtectionDomain pd, byte[] bytes) {
        if (name == null || loader == null) return null;
        boolean okhttpBuilder = OKHTTP_BUILDER.equals(name);
        if (!okhttpBuilder && skip(name)) return null;
        boolean lib = LIB_API.equals(name);
        boolean mappers = MAPPERS.equals(name);
        boolean engine = ENGINE.equals(name);
        boolean prefs = PREFS.equals(name);
        boolean dex2jar = DEX2JAR.equals(name);
        boolean hasPattern = !okhttpBuilder && indexOf(bytes, NEEDLE) >= 0;
        boolean hasStable = !okhttpBuilder && !lib && !mappers && !engine && !prefs && !dex2jar && indexOf(bytes, STABLE) >= 0;
        if (!okhttpBuilder && !lib && !mappers && !engine && !prefs && !dex2jar && !hasPattern && !hasStable) return null;
        try {
            ClassReader cr = new ClassReader(bytes);
            ClassWriter cw = new ClassWriter(0);
            boolean[] changed = {false};
            cr.accept(new ClassVisitor(Opcodes.ASM9, cw) {
                @Override
                public MethodVisitor visitMethod(int access, String n, String d, String sig, String[] ex) {
                    boolean link = mappers && "link".equals(n) && LINK_DESC.equals(d);
                    boolean exec = engine && "execute".equals(n) && EXEC_DESC.equals(d);
                    boolean links = engine && "loadLinks".equals(n) && LINKS_DESC.equals(d);
                    boolean persist = prefs && "persist".equals(n);
                    boolean okhttpInit = okhttpBuilder && "<init>".equals(n) && "()V".equals(d);
                    return new MethodVisitor(Opcodes.ASM9, super.visitMethod(access, n, d, sig, ex)) {
                        // execute: `Object r = Settings.handle(this, method, params, continuation); if (r != null) return r;`
                        // A coroutine resume re-enters with null arguments: handle gives null.
                        @Override
                        public void visitCode() {
                            super.visitCode();
                            if (!exec) return;
                            changed[0] = true;
                            Label go = new Label();
                            super.visitVarInsn(Opcodes.ALOAD, 0);
                            super.visitVarInsn(Opcodes.ALOAD, 1);
                            super.visitVarInsn(Opcodes.ALOAD, 2);
                            super.visitVarInsn(Opcodes.ALOAD, 3);
                            super.visitMethodInsn(Opcodes.INVOKESTATIC, "kasmayanstream/compat/Settings", "handle", "(Ljava/lang/Object;Ljava/lang/String;Lcom/fasterxml/jackson/databind/JsonNode;Lkotlin/coroutines/Continuation;)Ljava/lang/Object;", false);
                            super.visitInsn(Opcodes.DUP);
                            super.visitJumpInsn(Opcodes.IFNULL, go);
                            super.visitInsn(Opcodes.ARETURN);
                            super.visitLabel(go);
                            super.visitFrame(Opcodes.F_NEW, 4, new Object[] {ENGINE, "java/lang/String", "com/fasterxml/jackson/databind/JsonNode", "kotlin/coroutines/Continuation"}, 1, new Object[] {"java/lang/Object"});
                            super.visitInsn(Opcodes.POP);
                        }

                        // Mappers.link: `return AudioTracks.attach(map, link)`; the
                        // pair replaces the map on the stack, so only maxStack grows.
                        @Override
                        public void visitInsn(int op) {
                            if (link && op == Opcodes.ARETURN) {
                                changed[0] = true;
                                super.visitVarInsn(Opcodes.ALOAD, 1);
                                super.visitMethodInsn(Opcodes.INVOKESTATIC, "kasmayanstream/compat/AudioTracks", "attach", "(Ljava/util/Map;Ljava/lang/Object;)Ljava/util/Map;", false);
                            } else if (okhttpInit && op == Opcodes.RETURN) {
                                changed[0] = true;
                                super.visitVarInsn(Opcodes.ALOAD, 0);
                                super.visitInsn(Opcodes.ICONST_0);
                                super.visitMethodInsn(Opcodes.INVOKEVIRTUAL, OKHTTP_BUILDER, "fastFallback", "(Z)Lokhttp3/OkHttpClient$Builder;", false);
                                super.visitInsn(Opcodes.POP);
                            }
                            super.visitInsn(op);
                        }

                        @Override
                        public void visitMaxs(int maxStack, int maxLocals) {
                            int stack = link || links ? maxStack + 1 : okhttpInit ? maxStack + 2 : exec ? Math.max(maxStack, 4) : maxStack;
                            super.visitMaxs(stack, maxLocals);
                        }

                        @Override
                        public void visitFieldInsn(int op, String owner, String fn, String fd) {
                            // Compose `$stable = Parent.$stable` against a non-Compose API class
                            if (hasStable && op == Opcodes.GETSTATIC && "$stable".equals(fn) && "I".equals(fd) && !owner.equals(name)) {
                                changed[0] = true;
                                super.visitLdcInsn(Type.getObjectType(owner));
                                super.visitMethodInsn(Opcodes.INVOKESTATIC, "kasmayanstream/compat/ComposeStable", "of", "(Ljava/lang/Class;)I", false);
                                return;
                            }
                            // static init of the library's Jackson `mapper`: make it accept single quotes
                            if (lib && op == Opcodes.PUTSTATIC && LIB_API.equals(owner) && "mapper".equals(fn)) {
                                changed[0] = true;
                                super.visitMethodInsn(Opcodes.INVOKESTATIC, "kasmayanstream/compat/JsonCompat", "lenient", LENIENT_DESC, false);
                            }
                            super.visitFieldInsn(op, owner, fn, fd);
                        }

                        @Override
                        public void visitMethodInsn(int op, String owner, String mn, String md, boolean itf) {
                            if (links && op == Opcodes.INVOKESTATIC && "java/util/Collections".equals(owner) && "synchronizedList".equals(mn)) {
                                // Both lists are made before the first suspension: local 2 is still `data`.
                                changed[0] = true;
                                super.visitVarInsn(Opcodes.ALOAD, 2);
                                super.visitMethodInsn(Opcodes.INVOKESTATIC, "kasmayanstream/compat/LinkStream", "list", "(Ljava/util/List;Ljava/lang/String;)Ljava/util/List;", false);
                            } else if (persist && op == Opcodes.INVOKEVIRTUAL && "java/util/Properties".equals(owner) && "store".equals(mn)
                                    && "(Ljava/io/OutputStream;Ljava/lang/String;)V".equals(md)) {
                                changed[0] = true;
                                super.visitMethodInsn(Opcodes.INVOKESTATIC, "kasmayanstream/compat/Settings", "store", "(Ljava/util/Properties;Ljava/io/OutputStream;Ljava/lang/String;)V", false);
                            } else if (dex2jar && op == Opcodes.INVOKEVIRTUAL && "java/io/File".equals(owner) && "renameTo".equals(mn)
                                    && "(Ljava/io/File;)Z".equals(md)) {
                                changed[0] = true;
                                super.visitMethodInsn(Opcodes.INVOKESTATIC, "kasmayanstream/compat/FileCompat", "renameTo", "(Ljava/io/File;Ljava/io/File;)Z", false);
                            } else if (hasPattern && op == Opcodes.INVOKESTATIC && PATTERN.equals(owner) && "compile".equals(mn)) {
                                changed[0] = true;
                                super.visitMethodInsn(op, TARGET, mn, md, false);
                            } else {
                                super.visitMethodInsn(op, owner, mn, md, itf);
                            }
                        }
                    };
                }
            }, engine ? ClassReader.EXPAND_FRAMES : 0);
            return changed[0] ? cw.toByteArray() : null;
        } catch (Throwable t) {
            return null; // never break class loading
        }
    }

    private static int indexOf(byte[] h, byte[] n) {
        outer:
        for (int i = 0; i <= h.length - n.length; i++) {
            for (int j = 0; j < n.length; j++) if (h[i + j] != n[j]) continue outer;
            return i;
        }
        return -1;
    }
}
