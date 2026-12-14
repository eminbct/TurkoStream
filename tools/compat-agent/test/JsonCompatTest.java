import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import kotlin.Unit;
import kotlin.coroutines.EmptyCoroutineContext;
import kotlinx.coroutines.BuildersKt;
import com.lagradost.cloudstream3.MainAPIKt;
import com.lagradost.cloudstream3.extractors.helper.JwPlayerHelper;

/**
 * Regression test for "Bağlantı alınamadı: oynatılabilir bağlantı yok" (DiziBox -> Vidmoly).
 * Vidmoly serves {@code sources: [{ file: '...' }]} (single-quoted JS literal). The CloudStream
 * library's JwPlayerHelper parses it with tryParseJson (kotlinx, then Jackson); both reject single
 * quotes, so no link was produced. Run with -javaagent:kasmayanstream-compat.jar; without it the
 * single-quote cases fail, which is the bug. The fixture uses a .mp4 URL: no network is touched.
 */
public class JsonCompatTest {
    static int failed = 0;

    static void check(boolean ok, String what) {
        System.out.println((ok ? "PASS " : "FAIL ") + what);
        if (!ok) failed++;
    }

    static List<String> extract(String script) throws Exception {
        List<String> urls = Collections.synchronizedList(new ArrayList<>());
        BuildersKt.runBlocking(EmptyCoroutineContext.INSTANCE, (scope, cont) ->
                JwPlayerHelper.INSTANCE.extractStreamLinks(script, "Test", "https://example.invalid",
                        l -> { urls.add(l.getUrl()); return Unit.INSTANCE; },
                        s -> Unit.INSTANCE,
                        Collections.emptyMap(), cont));
        return urls;
    }

    static String page(String sources) {
        return "<script>jwplayer('vplayer').setup({\n  sources: " + sources + ",\n  image: \"https://example.invalid/i.jpg\",\n  label: \"720p HD\"\n});</script>";
    }

    public static void main(String[] a) throws Exception {
        String u = "https://cdn.example.invalid/v/1/video.mp4?t=abc_-=&s=1&e=2";
        // The shape Vidmoly serves today.
        List<String> single = extract(page("[{ file: '" + u + "' }]"));
        check(single.equals(List.of(u)), "single-quoted value (Vidmoly) -> link extracted: " + single);
        // Shapes that already worked must keep working.
        List<String> dbl = extract(page("[{ file: \"" + u + "\" }]"));
        check(dbl.equals(List.of(u)), "double-quoted value -> unchanged: " + dbl);
        List<String> json = extract(page("[{\"file\":\"" + u + "\",\"label\":\"720p\",\"type\":\"mp4\"}]"));
        check(json.equals(List.of(u)), "strict JSON -> unchanged: " + json);
        // Garbage still yields nothing instead of a bogus link.
        List<String> bad = extract(page("[{ file: 'oops ]"));
        check(bad.isEmpty(), "malformed literal -> no links: " + bad);
        // The mapper itself.
        check(MainAPIKt.getMapper().getFactory().isEnabled(com.fasterxml.jackson.core.JsonParser.Feature.ALLOW_SINGLE_QUOTES), "mapper: ALLOW_SINGLE_QUOTES");
        check(MainAPIKt.getMapper().getFactory().isEnabled(com.fasterxml.jackson.core.JsonParser.Feature.ALLOW_UNQUOTED_FIELD_NAMES), "mapper: ALLOW_UNQUOTED_FIELD_NAMES");
        check(MainAPIKt.getMapper().getFactory().isEnabled(com.fasterxml.jackson.core.JsonParser.Feature.ALLOW_TRAILING_COMMA), "mapper: ALLOW_TRAILING_COMMA");
        boolean lenientParsed = false;
        try {
            com.fasterxml.jackson.databind.JsonNode n = MainAPIKt.getMapper().readTree("{a: 1, \"b\": [1,2,],}");
            lenientParsed = n.get("a").asInt() == 1 && n.get("b").size() == 2 && n.get("b").get(1).asInt() == 2;
        } catch (Exception ignored) {
        }
        check(lenientParsed, "mapper: unquoted field names + trailing comma parses");

        System.out.println(failed == 0 ? "ALL PASS" : failed + " FAILED");
        System.exit(failed == 0 ? 0 : 1);
    }
}
