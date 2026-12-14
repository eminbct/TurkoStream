import java.io.File;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.stream.Stream;
import kasmayanstream.compat.FileCompat;

/**
 * Tests {@link FileCompat#renameTo(File, File)} and its tree-copy fallback
 * (ensuring {@code meta.properties} is copied last).
 */
public class FileCompatTest {
    static int failed = 0;

    static void check(boolean ok, String what) {
        System.out.println((ok ? "PASS " : "FAIL ") + what);
        if (!ok) failed++;
    }

    static void deleteTree(Path root) throws Exception {
        if (!Files.exists(root)) return;
        try (Stream<Path> walk = Files.walk(root)) {
            walk.sorted(Comparator.reverseOrder()).forEach(p -> {
                try {
                    Files.deleteIfExists(p);
                } catch (Exception ignored) {
                }
            });
        }
    }

    public static void main(String[] a) throws Exception {
        Path root = Files.createTempDirectory("ks-filecompat-test");
        try {
            // 1) Normal rename succeeds.
            File src1 = root.resolve("src1").toFile();
            File dst1 = root.resolve("dst1").toFile();
            src1.mkdirs();
            Files.writeString(src1.toPath().resolve("a.jar"), "jar1", StandardCharsets.UTF_8);
            check(FileCompat.renameTo(src1, dst1) && dst1.isDirectory() && !src1.exists(), "renameTo succeeds");

            // 2) Existing dst returns false immediately.
            File src2 = root.resolve("src2").toFile();
            File dst2 = root.resolve("dst2").toFile();
            src2.mkdirs();
            dst2.mkdirs();
            long t0 = System.nanoTime();
            boolean r2 = FileCompat.renameTo(src2, dst2);
            long ms = (System.nanoTime() - t0) / 1_000_000L;
            check(!r2 && ms < 500, "dst exists -> false immediately (" + ms + " ms)");

            // 3) Copy fallback copies full tree with meta.properties LAST.
            File src3 = root.resolve("src3").toFile();
            File dst3 = root.resolve("dst3").toFile();
            new File(src3, "sub").mkdirs();
            Files.writeString(src3.toPath().resolve("meta.properties"), "ok=1\n", StandardCharsets.UTF_8);
            Files.writeString(src3.toPath().resolve("classes.jar"), "jarbytes", StandardCharsets.UTF_8);
            Files.writeString(src3.toPath().resolve("sub/extra.txt"), "extra", StandardCharsets.UTF_8);

            Method copyFallback = FileCompat.class.getDeclaredMethod("copyFallback", File.class, File.class, List.class);
            copyFallback.setAccessible(true);
            List<String> order = new ArrayList<>();
            boolean copied = (Boolean) copyFallback.invoke(null, src3, dst3, order);
            check(copied && dst3.isDirectory(), "copyFallback copies directory tree");
            check(order.size() == 3 && "meta.properties".equals(order.get(order.size() - 1)),
                    "meta.properties copied last: " + order);
            check("jarbytes".equals(Files.readString(dst3.toPath().resolve("classes.jar"), StandardCharsets.UTF_8))
                    && "extra".equals(Files.readString(dst3.toPath().resolve("sub/extra.txt"), StandardCharsets.UTF_8))
                    && "ok=1\n".equals(Files.readString(dst3.toPath().resolve("meta.properties"), StandardCharsets.UTF_8)),
                    "copied contents match");

            // 4) Plain file copy fallback.
            File fsrc = root.resolve("plain.txt").toFile();
            File fdst = root.resolve("plain-copy.txt").toFile();
            Files.writeString(fsrc.toPath(), "hello", StandardCharsets.UTF_8);
            boolean fcopied = (Boolean) copyFallback.invoke(null, fsrc, fdst, null);
            check(fcopied && "hello".equals(Files.readString(fdst.toPath(), StandardCharsets.UTF_8)), "plain file copyFallback");
        } finally {
            deleteTree(root);
        }

        System.out.println(failed == 0 ? "ALL PASS" : failed + " FAILED");
        System.exit(failed == 0 ? 0 : 1);
    }
}
