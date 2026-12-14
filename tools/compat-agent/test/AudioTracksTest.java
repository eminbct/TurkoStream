import java.util.List;
import java.util.Map;
import com.lagradost.cloudstream3.AudioFile;
import com.lagradost.cloudstream3.utils.ExtractorLink;
import com.lagradost.cloudstream3.utils.ExtractorLinkType;
import dev.akash.cs3engine.Mappers;

/**
 * Operation 05: {@code Mappers.link} must forward a link's separate audio tracks with their own
 * headers (and nothing else of the link's). Run with -javaagent:kasmayanstream-compat.jar; without
 * the agent the engine drops them, which is what the hook fixes. No network is touched.
 */
public class AudioTracksTest {
    static int failed = 0;

    static void check(boolean ok, String what) {
        System.out.println((ok ? "PASS " : "FAIL ") + what);
        if (!ok) failed++;
    }

    @SuppressWarnings("unchecked")
    public static void main(String[] a) {
        AudioFile dub = new AudioFile("https://audio.example.invalid/tr.m4a", Map.of("Referer", "https://audio.example.invalid/"));
        ExtractorLink with = new ExtractorLink("Src", "Src 1080p", "https://video.example.invalid/v.m3u8",
                "https://video.example.invalid/", 1080, Map.of("Cookie", "secret=1"), null, ExtractorLinkType.M3U8, List.of(dub));
        Map<String, Object> out = Mappers.INSTANCE.link(with);
        Object tracks = out.get("audioTracks");
        check(tracks instanceof List && ((List<?>) tracks).size() == 1, "audioTracks forwarded");
        if (tracks instanceof List && !((List<?>) tracks).isEmpty()) {
            Map<String, Object> t = (Map<String, Object>) ((List<?>) tracks).get(0);
            check("https://audio.example.invalid/tr.m4a".equals(t.get("url")), "track url");
            Map<String, String> h = (Map<String, String>) t.get("headers");
            check(h != null && "https://audio.example.invalid/".equals(h.get("Referer")) && !h.containsKey("Cookie"), "track keeps only its own headers");
        }
        check("https://video.example.invalid/v.m3u8".equals(out.get("url")), "link url unchanged");

        ExtractorLink without = new ExtractorLink("Src", "Src", "https://video.example.invalid/v.mp4",
                "", 720, Map.of(), null, ExtractorLinkType.VIDEO, List.of());
        check(!Mappers.INSTANCE.link(without).containsKey("audioTracks"), "no key without tracks");
        if (failed > 0) System.exit(1);
    }
}
