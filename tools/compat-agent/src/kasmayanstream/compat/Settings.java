package kasmayanstream.compat;

import android.content.SharedPreferences;
import com.fasterxml.jackson.databind.JsonNode;
import dev.akash.cs3engine.stubs.FilePreferences;
import java.io.IOException;
import java.io.OutputStream;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.util.ArrayList;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Properties;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import kotlin.coroutines.Continuation;

/**
 * Native extension settings (OP07.2). Extensions whose own settings screen is Jetpack Compose
 * cannot draw it here (no Compose runtime), so the app shows its own form and reads and writes
 * the extension's preferences through these engine methods, hooked in front of
 * {@code Engine.execute}:
 * <ul>
 * <li>{@code kasPrefsGet {name, keys}} → {@code {values: {key: value}}} (absent keys left out)</li>
 * <li>{@code kasPrefsPut {name, values: {key: value|null}, transient: [key]}} → {@code {ok: true}};
 *     written through the engine's own {@link FilePreferences} editor, so the extension's change
 *     listeners fire. {@code transient} keys (secrets) stay in memory only: {@link #store} leaves
 *     them out of the file, and the app pushes them again after each engine start.</li>
 * <li>{@code kasProviders} → {@code [{name, sections: [{name, data, horizontal}]}]}: every
 *     loaded provider's main-page sections, which an aggregator extension builds its catalog from.</li>
 * </ul>
 * Any other method goes on to the engine unchanged ({@code null}).
 */
public final class Settings {
    private Settings() {}

    /** key → the encoded values ({@code s:...}) that must not be written to disk. */
    private static final Map<String, Set<String>> SECRET = new ConcurrentHashMap<>();
    private static final int MAX_NAME = 128;

    public static Object handle(Object engine, String method, JsonNode params, Continuation<?> cont) throws Exception {
        if (method == null) return null;
        if (!method.startsWith("kas")) {
            LinkStream.begin(method, params, cont);
            return null;
        }
        switch (method) {
            case "kasCancel": return LinkStream.cancel(params);
            case "kasPrefsGet": return get(params);
            case "kasPrefsPut": return put(params);
            case "kasProviders": return providers(engine);
            default: throw new IllegalArgumentException("unknown method " + method);
        }
    }

    private static String prefsName(JsonNode params) {
        String name = params.path("name").asText("");
        // A preferences name becomes a file name in shared_prefs: no paths.
        if (name.isEmpty() || name.length() > MAX_NAME || !name.matches("[A-Za-z0-9_.\\- ]+") || name.startsWith(".")) {
            throw new IllegalArgumentException("bad preferences name");
        }
        return name;
    }

    private static Map<String, Object> get(JsonNode params) {
        SharedPreferences prefs = FilePreferences.get(prefsName(params));
        Map<String, ?> all = prefs.getAll();
        Map<String, Object> values = new LinkedHashMap<>();
        for (JsonNode k : params.path("keys")) {
            Object v = all.get(k.asText());
            if (v instanceof Set) v = new ArrayList<>((Set<?>) v);
            if (v != null) values.put(k.asText(), v);
        }
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("values", values);
        return out;
    }

    private static Map<String, Object> put(JsonNode params) {
        SharedPreferences.Editor ed = FilePreferences.get(prefsName(params)).edit();
        Set<String> secret = new LinkedHashSet<>();
        for (JsonNode k : params.path("transient")) secret.add(k.asText());
        Iterator<Map.Entry<String, JsonNode>> it = params.path("values").fields();
        while (it.hasNext()) {
            Map.Entry<String, JsonNode> e = it.next();
            String k = e.getKey();
            JsonNode v = e.getValue();
            if (v.isNull()) {
                ed.remove(k);
            } else if (v.isBoolean()) {
                ed.putBoolean(k, v.booleanValue());
            } else if (v.isInt()) {
                ed.putInt(k, v.intValue());
            } else if (v.isIntegralNumber()) {
                ed.putLong(k, v.longValue());
            } else if (v.isNumber()) {
                ed.putFloat(k, v.floatValue());
            } else if (v.isArray()) {
                Set<String> set = new LinkedHashSet<>();
                for (JsonNode x : v) set.add(x.asText());
                ed.putStringSet(k, set);
            } else if (v.isTextual()) {
                if (secret.contains(k)) SECRET.computeIfAbsent(k, x -> ConcurrentHashMap.newKeySet()).add("s:" + v.textValue());
                ed.putString(k, v.textValue());
            } else {
                throw new IllegalArgumentException("unsupported value for " + k);
            }
        }
        ed.commit();
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("ok", true);
        return out;
    }

    private static List<Map<String, Object>> providers(Object engine) throws Exception {
        Field f = engine.getClass().getDeclaredField("providers");
        f.setAccessible(true);
        List<Map<String, Object>> out = new ArrayList<>();
        for (Object api : ((Map<?, ?>) f.get(engine)).values()) {
            Map<String, Object> p = new LinkedHashMap<>();
            p.put("name", call(api, "getName"));
            List<Map<String, Object>> sections = new ArrayList<>();
            try {
                for (Object d : (List<?>) call(api, "getMainPage")) {
                    Map<String, Object> s = new LinkedHashMap<>();
                    s.put("name", call(d, "getName"));
                    s.put("data", call(d, "getData"));
                    s.put("horizontal", call(d, "getHorizontalImages"));
                    sections.add(s);
                }
            } catch (Throwable t) {
                p.put("error", String.valueOf(t)); // one provider's getter must not hide the others
            }
            p.put("sections", sections);
            out.add(p);
        }
        return out;
    }

    private static Object call(Object o, String getter) throws Exception {
        Method m = o.getClass().getMethod(getter);
        m.setAccessible(true);
        return m.invoke(o);
    }

    /** {@code FilePreferences.persist}'s {@code props.store(out, comment)}: without the secrets. */
    public static void store(Properties props, OutputStream out, String comment) throws IOException {
        Properties kept = new Properties();
        for (String k : props.stringPropertyNames()) {
            String v = props.getProperty(k);
            Set<String> s = SECRET.get(k);
            if (s == null || !s.contains(v)) kept.setProperty(k, v);
        }
        kept.store(out, comment);
    }
}
