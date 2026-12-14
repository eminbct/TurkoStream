package kasmayanstream.compat;

import java.lang.reflect.Method;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * Forwards {@code ExtractorLink.getAudioTracks()} (CloudStream {@code AudioFile}: url + headers)
 * in the engine's {@code Mappers.link} answer as {@code "audioTracks"}. The engine's mapper drops
 * them; the {@link Agent} calls {@link #attach} right before {@code link} returns. Each track keeps
 * only its own headers. An AudioFile has no language field, so none is invented here.
 * Reflection keeps the agent free of a compile-time dependency on the library; any failure leaves
 * the answer exactly as the engine built it.
 */
public final class AudioTracks {
    private AudioTracks() {}

    @SuppressWarnings({"unchecked", "rawtypes"})
    public static Map attach(Map out, Object link) {
        try {
            if (out == null || link == null) return out;
            Method get = link.getClass().getMethod("getAudioTracks");
            Object v = get.invoke(link);
            if (!(v instanceof List) || ((List) v).isEmpty()) return out;
            List<Map<String, Object>> tracks = new ArrayList<>();
            for (Object a : (List) v) {
                if (a == null) continue;
                Object url = a.getClass().getMethod("getUrl").invoke(a);
                if (!(url instanceof String) || ((String) url).isEmpty()) continue;
                Object headers = a.getClass().getMethod("getHeaders").invoke(a);
                Map<String, Object> t = new LinkedHashMap<>();
                t.put("url", url);
                t.put("headers", headers instanceof Map ? headers : new LinkedHashMap<>());
                tracks.add(t);
            }
            if (!tracks.isEmpty()) out.put("audioTracks", tracks);
        } catch (Throwable ignored) {
            // never change a link because of this hook
        }
        return out;
    }
}
