package kasmayanstream.compat;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import dev.akash.cs3engine.host.HostHooks;
import java.util.ArrayList;
import java.util.Collection;
import java.util.IdentityHashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import kotlin.Unit;
import kotlin.coroutines.Continuation;
import kotlin.jvm.functions.Function1;
import kotlinx.coroutines.Job;

/**
 * Tells the app about each link and subtitle as a plugin's {@code loadLinks} finds it, and lets the
 * app stop a call it no longer waits for.
 * <p>The engine collects a {@code loadLinks} into two lists and answers once at the end (or at the
 * time limit). The {@link Agent} makes it build those lists with {@link #list}: same content, same
 * locking ({@code synchronized(list)}), but each {@code add} is also sent as
 * {@code {"event": "kasLink"|"kasSub", "tag": N, "item": {...}}}. The final answer is unchanged.
 * <p>{@code tag} is the {@code kasTag} the app put in the call's params; calls without it send
 * nothing. {@code kasCancel {tag}} cancels that call's coroutine, as CloudStream does when its
 * screen is left: the engine then cancels the plugin's own work.
 */
public final class LinkStream {
    private LinkStream() {}

    private static final ObjectMapper JSON = new ObjectMapper();
    /** The {@code data} string of a running call (this very object) → its tag. */
    private static final Map<String, Long> TAGS = new IdentityHashMap<>();
    private static final Map<Long, Job> JOBS = new ConcurrentHashMap<>();

    /** Called in front of {@code Engine.execute} for every method. */
    static void begin(String method, JsonNode params, Continuation<?> cont) {
        try {
            if (params == null || !params.path("kasTag").isIntegralNumber()) return;
            long tag = params.path("kasTag").asLong();
            Job job = cont == null ? null : (Job) cont.getContext().get(Job.Key);
            if (job == null) return;
            // Jackson gives the same String each time; the engine passes it on to loadLinks.
            String data = "loadLinks".equals(method) && params.path("data").isTextual() ? params.path("data").asText() : null;
            if (data != null) synchronized (TAGS) { TAGS.put(data, tag); }
            JOBS.put(tag, job);
            job.invokeOnCompletion(new Function1<Throwable, Unit>() {
                @Override public Unit invoke(Throwable t) {
                    JOBS.remove(tag);
                    if (data != null) synchronized (TAGS) { TAGS.remove(data); }
                    return Unit.INSTANCE;
                }
            });
        } catch (Throwable ignored) {
            // the call itself must go on
        }
    }

    static Object cancel(JsonNode params) {
        Job job = JOBS.remove(params.path("tag").asLong(-1));
        if (job != null) job.cancel(null);
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("ok", job != null);
        return out;
    }

    /** In place of the engine's {@code Collections.synchronizedList}. */
    public static <T> List<T> list(List<T> empty, String data) {
        Long tag;
        synchronized (TAGS) { tag = TAGS.get(data); }
        return new Heard<>(empty, tag);
    }

    /** A list guarded by its own monitor, like a synchronizedList, that reports what is added. */
    private static final class Heard<T> extends ArrayList<T> {
        private static final long serialVersionUID = 1L;
        private final transient Long tag;

        Heard(Collection<T> from, Long tag) {
            super(from);
            this.tag = tag;
        }

        @Override public boolean add(T item) {
            synchronized (this) { super.add(item); }
            tell(tag, item);
            return true;
        }
        @Override public synchronized int size() { return super.size(); }
        @Override public synchronized boolean isEmpty() { return super.isEmpty(); }
        @Override public synchronized T get(int i) { return super.get(i); }
        @Override public synchronized Object[] toArray() { return super.toArray(); }
        @Override public synchronized <A> A[] toArray(A[] a) { return super.toArray(a); }
    }

    private static void tell(Long tag, Object item) {
        if (tag == null || !(item instanceof Map)) return;
        try {
            Map<String, Object> event = new LinkedHashMap<>();
            // Only a subtitle has a language field (engine Mappers).
            event.put("event", ((Map<?, ?>) item).containsKey("lang") ? "kasSub" : "kasLink");
            event.put("tag", tag);
            event.put("item", item);
            Function1<String, Unit> out = HostHooks.INSTANCE.getEvent();
            if (out != null) out.invoke(JSON.writeValueAsString(event));
        } catch (Throwable ignored) {
            // the final answer still carries it
        }
    }
}
