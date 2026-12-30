import android.content.SharedPreferences;
import com.fasterxml.jackson.databind.ObjectMapper;
import dev.akash.cs3engine.Engine;
import dev.akash.cs3engine.PluginLoader;
import dev.akash.cs3engine.stubs.FilePreferences;
import java.io.File;
import java.lang.reflect.Proxy;
import java.nio.file.Files;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import kotlin.coroutines.Continuation;
import kotlin.coroutines.CoroutineContext;
import kotlin.coroutines.EmptyCoroutineContext;

/**
 * OP07.2: the engine answers kasPrefsGet / kasPrefsPut / kasProviders (native extension
 * settings) through the agent's hook in Engine.execute; transient values (secrets) never reach
 * the preferences file; other methods still reach the engine. Without the agent the kas*
 * methods are unknown to the engine (expected failure).
 */
public class SettingsTest {
    static int failed = 0;
    static final ObjectMapper M = new ObjectMapper();

    static void check(boolean ok, String what) {
        System.out.println((ok ? "PASS " : "FAIL ") + what);
        if (!ok) failed++;
    }

    static Object exec(Engine e, String method, String params) throws Exception {
        Continuation<Object> c = new Continuation<Object>() {
            public CoroutineContext getContext() { return EmptyCoroutineContext.INSTANCE; }
            public void resumeWith(Object r) {}
        };
        return e.execute(method, M.readTree(params), c);
    }

    @SuppressWarnings("unchecked")
    public static void main(String[] a) throws Exception {
        File dir = Files.createTempDirectory("ks-settings-test").toFile();
        System.setProperty("cs3.dataDir", dir.getPath());
        PluginLoader loader = (PluginLoader) Proxy.newProxyInstance(SettingsTest.class.getClassLoader(), new Class<?>[] {PluginLoader.class}, (p, m, args) -> null);
        Engine e = new Engine(loader, () -> null, "test", null, 60_000L, 1_000L);

        List<String> heard = new ArrayList<>();
        SharedPreferences prefs = FilePreferences.get("Demo");
        prefs.registerOnSharedPreferenceChangeListener((sp, k) -> heard.add(k));
        Object put;
        try {
            put = exec(e, "kasPrefsPut", "{\"name\":\"Demo\",\"values\":{\"url\":\"https://srv.example.invalid\",\"password\":\"hunter2\",\"on\":true,\"n\":3,\"gone\":null},\"transient\":[\"password\"]}");
        } catch (Throwable t) {
            check(false, "kasPrefsPut answered (" + t + ")");
            System.exit(1);
            return;
        }
        check(put instanceof Map && Boolean.TRUE.equals(((Map<String, Object>) put).get("ok")), "kasPrefsPut ok");
        check("hunter2".equals(prefs.getString("password", null)) && prefs.getBoolean("on", false) && prefs.getInt("n", 0) == 3, "values in memory");
        check(heard.contains("url") && heard.contains("password"), "change listeners fired");
        String file = new String(Files.readAllBytes(new File(dir, "shared_prefs/Demo.properties").toPath()), "UTF-8");
        check(file.contains("srv.example.invalid") && !file.contains("hunter2"), "secret kept off disk");

        Map<String, Object> got = (Map<String, Object>) exec(e, "kasPrefsGet", "{\"name\":\"Demo\",\"keys\":[\"url\",\"missing\",\"on\"]}");
        Map<String, Object> values = (Map<String, Object>) got.get("values");
        check("https://srv.example.invalid".equals(values.get("url")) && Boolean.TRUE.equals(values.get("on")) && !values.containsKey("missing"), "kasPrefsGet");

        boolean refused = false;
        try { exec(e, "kasPrefsGet", "{\"name\":\"../x\",\"keys\":[]}"); } catch (IllegalArgumentException x) { refused = true; }
        check(refused, "path in prefs name refused");
        check(exec(e, "kasProviders", "{}") instanceof List, "kasProviders lists providers");
        check(exec(e, "providers", "{}") instanceof List, "other methods reach the engine");
        if (failed > 0) System.exit(1);
    }
}
