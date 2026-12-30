import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.lagradost.cloudstream3.MainAPI;
import com.lagradost.cloudstream3.SubtitleFile;
import com.lagradost.cloudstream3.utils.ExtractorLink;
import com.lagradost.cloudstream3.utils.ExtractorLinkType;
import dev.akash.cs3engine.Engine;
import dev.akash.cs3engine.PluginLoader;
import dev.akash.cs3engine.host.HostHooks;
import java.io.File;
import java.lang.reflect.Field;
import java.lang.reflect.Proxy;
import java.nio.file.Files;
import java.util.List;
import java.util.Map;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.TimeUnit;
import kotlin.Unit;
import kotlin.coroutines.Continuation;
import kotlin.coroutines.EmptyCoroutineContext;
import kotlin.jvm.functions.Function1;
import kotlinx.coroutines.BuildersKt;
import kotlinx.coroutines.CoroutineStart;
import kotlinx.coroutines.DelayKt;
import kotlinx.coroutines.GlobalScope;
import kotlinx.coroutines.Job;
import kotlin.coroutines.intrinsics.IntrinsicsKt;

/**
 * OP20: with the agent a real engine sends each link the moment the plugin finds it (tagged with
 * the call), the final answer stays complete, untagged calls send nothing, and kasCancel ends the
 * plugin's running work. Without the agent no event arrives (expected failure).
 */
public class LinkStreamTest {
    static int failed = 0;
    static final ObjectMapper M = new ObjectMapper();
    static final BlockingQueue<JsonNode> EVENTS = new LinkedBlockingQueue<>();
    static final BlockingQueue<JsonNode> ANSWERS = new LinkedBlockingQueue<>();
    static final CountDownLatch GO = new CountDownLatch(1);
    static final CountDownLatch STOPPED = new CountDownLatch(1);

    static void check(boolean ok, String what) {
        System.out.println((ok ? "PASS " : "FAIL ") + what);
        if (!ok) failed++;
    }

    static ExtractorLink link(int q) {
        return new ExtractorLink("Src", "Görüntü " + q, "https://cdn.example.invalid/" + q, "", q, Map.of("X-A", "b"), null, ExtractorLinkType.VIDEO, List.of());
    }

    static class Slow extends MainAPI {
        @Override public String getName() { return "Slow"; }
        @Override public Object loadLinks(String data, boolean cast, Function1<? super SubtitleFile, Unit> sub, Function1<? super ExtractorLink, Unit> cb, Continuation<? super Boolean> c) {
            cb.invoke(link(720));
            if (data.startsWith("hang")) {
                ((Job) c.getContext().get(Job.Key)).invokeOnCompletion(t -> { STOPPED.countDown(); return Unit.INSTANCE; });
                DelayKt.delay(60_000L, (Continuation) c);
                return IntrinsicsKt.getCOROUTINE_SUSPENDED();
            }
            try { GO.await(10, TimeUnit.SECONDS); } catch (InterruptedException e) { return false; }
            sub.invoke(new SubtitleFile("Türkçe", "https://cdn.example.invalid/tr.srt"));
            cb.invoke(link(1080));
            return true;
        }
    }

    @SuppressWarnings({"unchecked", "rawtypes"})
    static void send(Engine e, String json) {
        BuildersKt.launch(GlobalScope.INSTANCE, EmptyCoroutineContext.INSTANCE, CoroutineStart.DEFAULT, (scope, cont) -> {
            Continuation back = (Continuation) cont;
            Object r = e.respond(json, new Continuation<String>() {
                public kotlin.coroutines.CoroutineContext getContext() { return back.getContext(); }
                public void resumeWith(Object x) { if (x instanceof String) answer((String) x); back.resumeWith(Unit.INSTANCE); }
            });
            if (r instanceof String) { answer((String) r); return Unit.INSTANCE; }
            return r;
        });
    }

    static void answer(String s) {
        try { ANSWERS.add(M.readTree(s)); } catch (Exception x) { throw new RuntimeException(x); }
    }

    static JsonNode ask(Engine e, String json) throws Exception {
        send(e, json);
        return ANSWERS.poll(10, TimeUnit.SECONDS);
    }

    @SuppressWarnings("unchecked")
    public static void main(String[] a) throws Exception {
        File dir = Files.createTempDirectory("ks-links-test").toFile();
        System.setProperty("cs3.dataDir", dir.getPath());
        PluginLoader loader = (PluginLoader) Proxy.newProxyInstance(LinkStreamTest.class.getClassLoader(), new Class<?>[] {PluginLoader.class}, (p, m, args) -> null);
        Engine e = new Engine(loader, () -> null, "test", null, 60_000L, 1_000L);
        Field f = Engine.class.getDeclaredField("providers");
        f.setAccessible(true);
        ((Map<String, MainAPI>) f.get(e)).put("Slow", new Slow());
        HostHooks.INSTANCE.setEvent(s -> { try { EVENTS.add(M.readTree(s)); } catch (Exception x) { throw new RuntimeException(x); } return Unit.INSTANCE; });

        send(e, "{\"id\":1,\"method\":\"loadLinks\",\"params\":{\"provider\":\"Slow\",\"data\":\"a\",\"timeoutMs\":30000,\"kasTag\":41}}");
        JsonNode first = EVENTS.poll(3, TimeUnit.SECONDS);
        check(first != null && "kasLink".equals(first.path("event").asText()) && first.path("tag").asLong() == 41
                && first.path("item").path("quality").asInt() == 720 && "b".equals(first.path("item").path("headers").path("X-A").asText()), "first link sent while the plugin still works: " + (first != null));
        check(ANSWERS.isEmpty(), "no answer yet");
        GO.countDown();
        JsonNode done = ANSWERS.poll(10, TimeUnit.SECONDS);
        check(done != null && done.path("result").path("links").size() == 2 && done.path("result").path("subtitles").size() == 1
                && done.path("result").path("completed").asBoolean(), "final answer complete");
        JsonNode sub = EVENTS.poll(1, TimeUnit.SECONDS), second = EVENTS.poll(1, TimeUnit.SECONDS);
        check(sub != null && "kasSub".equals(sub.path("event").asText()) && "Türkçe".equals(sub.path("item").path("lang").asText()), "subtitle event");
        check(second != null && done != null && second.path("item").equals(done.path("result").path("links").path(1)), "event equals the answer's link");

        ask(e, "{\"id\":2,\"method\":\"loadLinks\",\"params\":{\"provider\":\"Slow\",\"data\":\"a\"}}");
        check(EVENTS.isEmpty(), "untagged call sends nothing");

        send(e, "{\"id\":3,\"method\":\"loadLinks\",\"params\":{\"provider\":\"Slow\",\"data\":\"hang\",\"kasTag\":43}}");
        EVENTS.poll(3, TimeUnit.SECONDS);
        send(e, "{\"id\":4,\"method\":\"kasCancel\",\"params\":{\"tag\":43}}");
        check(STOPPED.await(5, TimeUnit.SECONDS), "kasCancel stops the plugin's work");
        if (failed > 0) System.exit(1);
        System.exit(0);
    }
}
