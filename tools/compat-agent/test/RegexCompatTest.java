import java.util.Random;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import kasmayanstream.compat.RegexRewrite;

/**
 * Regression test for "Detay alınamadı: java.lang.StackOverflowError" (Dizilla, Next.js page chunk).
 * Run with -javaagent:kasmayanstream-compat.jar (agent redirects Pattern.compile / kotlin.text.Regex).
 * Without the agent the stack-depth cases fail, which is the bug.
 */
public class RegexCompatTest {
    static int failed = 0;

    static void check(boolean ok, String what) {
        System.out.println((ok ? "PASS " : "FAIL ") + what);
        if (!ok) failed++;
    }

    // Pattern taken from the Dizilla plugin (Next.js flight data chunk).
    static final String NEXT_F = "self\\.__next_f\\.push\\(\\[1,\\s*\"((?:[^\"\\\\]|\\\\.)*)\"]\\)";

    static String chunk(int len) {
        StringBuilder b = new StringBuilder();
        Random r = new Random(1);
        while (b.length() < len) {
            int k = r.nextInt(10);
            b.append(k == 0 ? "\\\"" : k == 1 ? "\\n" : (char) ('a' + r.nextInt(26)));
        }
        return "<script>self.__next_f.push([1,\"" + b + "\"])</script>";
    }

    /** The JDK's own compile, reached by reflection so the agent does not redirect it. */
    static Pattern plainCompile(String p) {
        try { return (Pattern) Pattern.class.getMethod("compile", String.class).invoke(null, p); }
        catch (ReflectiveOperationException e) { throw new RuntimeException(e); }
    }

    static boolean survives(Runnable r) {
        try { r.run(); return true; } catch (StackOverflowError e) { return false; }
    }

    public static void main(String[] a) {
        String page = chunk(300_000);
        // 1. java.util.regex called directly (a Java plugin) and through Kotlin's Regex (Kotlin plugins).
        check(survives(() -> {
            Matcher m = Pattern.compile(NEXT_F).matcher(page);
            if (!m.find() || m.group(1).length() < 200_000) throw new IllegalStateException("no match");
        }), "Pattern.compile: 300 KB chunk with many escapes");
        check(survives(() -> {
            kotlin.text.Regex re = new kotlin.text.Regex(NEXT_F);
            kotlin.text.MatchResult m = re.find(page, 0);
            if (m == null || m.getGroupValues().get(1).length() < 200_000) throw new IllegalStateException("no match");
        }), "kotlin.text.Regex: 300 KB chunk with many escapes");

        // 2. Rewritten only when provably equivalent.
        check(RegexRewrite.rewrite(NEXT_F, 0).contains("*+)\"]"), "target pattern becomes possessive");
        String[] unsafe = {
            "(?:a|b)*b",                 // continuation can match inside the loop: backtracking matters
            "(?:[ab]|c)*c",
            "(?:a|a\\\\b)*x",            // first chars not disjoint
            "(?:a+|b)*c",                // variable width alternative
            "(?:a|b)*(c)?",              // optional continuation
            "(?:a|b)*",                  // nothing follows
            "(?:\\\\.|[^\"])*",          // nothing follows
        };
        for (String u : unsafe) check(RegexRewrite.rewrite(u, 0).equals(u), "unchanged: " + u);
        check(RegexRewrite.rewrite("(?:a|b)*c", Pattern.CASE_INSENSITIVE).equals("(?:a|b)*c"), "unchanged with CASE_INSENSITIVE");

        // 3. Same matches as the original on random input (short strings, so the original cannot overflow).
        String[] pats = {
            NEXT_F,
            "\"((?:[^\"\\\\]|\\\\.)*)\"",
            "'((?:[^'\\\\]|\\\\.)*)'\\s*;",
            "\\[((?:[^\\]\\\\]|\\\\.)+)]",
            "<((?:[^>\"]|\"[^\"]*\")*)>",   // not rewritable (variable width alt): must be unchanged and still correct
        };
        String alphabet = "ab\"'\\ ;[]<>n";
        Random r = new Random(7);
        int diffs = 0, tested = 0;
        for (String p : pats) {
            Pattern orig = plainCompile(p);
            Pattern fast = RegexRewrite.compile(p);
            for (int i = 0; i < 20000; i++) {
                int len = r.nextInt(24);
                StringBuilder s = new StringBuilder();
                for (int k = 0; k < len; k++) s.append(alphabet.charAt(r.nextInt(alphabet.length())));
                String in = s.toString();
                Matcher m1 = orig.matcher(in), m2 = fast.matcher(in);
                while (true) {
                    boolean f1 = m1.find(), f2 = m2.find();
                    tested++;
                    if (f1 != f2 || (f1 && (m1.start() != m2.start() || m1.end() != m2.end() || !java.util.Objects.equals(m1.group(1), m2.group(1))))) {
                        if (diffs++ < 3) System.out.println("  diff: " + p + " on " + in);
                    }
                    if (!f1 || !f2) break;
                }
            }
        }
        check(diffs == 0, "original vs rewritten: identical matches (" + tested + " comparisons)");

        System.out.println(failed == 0 ? "ALL PASS" : failed + " FAILED");
        System.exit(failed == 0 ? 0 : 1);
    }
}
