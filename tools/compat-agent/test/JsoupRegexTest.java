import org.jsoup.Jsoup;
import org.jsoup.nodes.Document;
import org.jsoup.select.Elements;

/**
 * Regression test for audit §3.1: plugin regexes jsoup compiles itself
 * (`Element.getElementsMatchingOwnText`, `getElementsMatchingText`, `:matches` selectors) must get
 * the same Android-compatible rewrite as `Pattern.compile` in plugin code.
 * With `org/jsoup/` skipped by the agent, a 300 KB Next.js-style text node
 * overflows the JVM stack (the sources silently disappear).
 * Run with -javaagent:kasmayanstream-compat.jar; without it the cases fail.
 */
public class JsoupRegexTest {
    static int failed = 0;

    static void check(boolean ok, String what) {
        System.out.println((ok ? "PASS " : "FAIL ") + what);
        if (!ok) failed++;
    }

    static final String NEXT_F = "self\\.__next_f\\.push\\(\\[1,\\s*\"((?:[^\"\\\\]|\\\\.)*)\"]\\)";

    static String page(int len) {
        StringBuilder b = new StringBuilder();
        java.util.Random r = new java.util.Random(1);
        while (b.length() < len) {
            int k = r.nextInt(10);
            b.append(k == 0 ? "\\\"" : (char) ('a' + r.nextInt(26)));
        }
        return "<html><body><div id=x>self.__next_f.push([1,\"" + b + "\"])</div></body></html>";
    }

    static boolean survives(Runnable r) {
        try { r.run(); return true; } catch (StackOverflowError e) { return false; }
    }

    public static void main(String[] a) {
        Document doc = Jsoup.parse(page(300_000));
        check(survives(() -> {
            Elements e = doc.getElementsMatchingOwnText(NEXT_F);
            if (e.isEmpty()) throw new IllegalStateException("no match");
        }), "Element.getElementsMatchingOwnText: 300 KB text node");
        check(survives(() -> {
            Elements e = doc.getElementsMatchingText(NEXT_F);
            if (e.isEmpty()) throw new IllegalStateException("no match");
        }), "Element.getElementsMatchingText: 300 KB text node");
        // Small input: same answer as before (the rewrite only applies to provably equivalent loops).
        Document small = Jsoup.parse("<p>self.__next_f.push([1,\"a\\\"b\"])</p><p>other</p>");
        check(small.getElementsMatchingOwnText(NEXT_F).size() == 1, "small input matches once");
        if (failed > 0) System.exit(1);
    }
}
