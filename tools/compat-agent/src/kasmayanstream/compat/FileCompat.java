package kasmayanstream.compat;

import java.io.File;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.stream.Stream;

/**
 * Windows-safe {@link File#renameTo(File)} replacement for {@code Dex2Jar}.
 *
 * Transient AV/indexer locks on Windows can make an atomic directory rename fail right after
 * conversion finishes. Retries with short backoff and falls back to copying the tree (copying
 * {@code meta.properties} last so {@code Dex2Jar.cached()} only sees a complete entry).
 */
public final class FileCompat {
    private static final long[] BACKOFF_MS = {50, 100, 200, 400, 800, 1000, 1000};

    private FileCompat() {}

    public static boolean renameTo(File src, File dst) {
        if (src.renameTo(dst)) return true;
        if (dst.exists()) return false;
        for (long delay : BACKOFF_MS) {
            try {
                Thread.sleep(delay);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                return false;
            }
            if (src.renameTo(dst)) return true;
            if (dst.exists()) return false;
        }
        return copyFallback(src, dst, null);
    }

    static boolean copyFallback(File src, File dst, List<String> copiedOrder) {
        Path srcPath = src.toPath();
        Path dstPath = dst.toPath();
        if (src.isDirectory()) {
            try {
                Files.createDirectories(dstPath);
                List<Path> regular = new ArrayList<>();
                List<Path> meta = new ArrayList<>();
                try (Stream<Path> walk = Files.walk(srcPath)) {
                    walk.forEach(p -> {
                        if (p.equals(srcPath)) return;
                        if (Files.isDirectory(p)) {
                            Path rel = srcPath.relativize(p);
                            try {
                                Files.createDirectories(dstPath.resolve(rel));
                            } catch (IOException e) {
                                throw new RuntimeException(e);
                            }
                        } else if ("meta.properties".equals(p.getFileName().toString())) {
                            meta.add(p);
                        } else {
                            regular.add(p);
                        }
                    });
                }
                for (Path p : regular) {
                    copyOne(srcPath, dstPath, p, copiedOrder);
                }
                for (Path p : meta) {
                    copyOne(srcPath, dstPath, p, copiedOrder);
                }
                return true;
            } catch (Throwable t) {
                deleteQuietly(dstPath);
                return false;
            }
        }
        try {
            Files.copy(srcPath, dstPath);
            if (copiedOrder != null) copiedOrder.add(src.getName());
            return true;
        } catch (IOException e) {
            return false;
        }
    }

    private static void copyOne(Path srcRoot, Path dstRoot, Path file, List<String> copiedOrder) throws IOException {
        Path rel = srcRoot.relativize(file);
        Path target = dstRoot.resolve(rel);
        Path parent = target.getParent();
        if (parent != null) Files.createDirectories(parent);
        Files.copy(file, target, StandardCopyOption.REPLACE_EXISTING);
        if (copiedOrder != null) copiedOrder.add(rel.toString().replace('\\', '/'));
    }

    private static void deleteQuietly(Path root) {
        if (!Files.exists(root)) return;
        try (Stream<Path> walk = Files.walk(root)) {
            walk.sorted(Comparator.reverseOrder()).forEach(p -> {
                try {
                    Files.deleteIfExists(p);
                } catch (IOException ignored) {
                }
            });
        } catch (IOException ignored) {
        }
    }
}
