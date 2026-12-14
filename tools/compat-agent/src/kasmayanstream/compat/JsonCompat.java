package kasmayanstream.compat;

import com.fasterxml.jackson.core.JsonParser;
import com.fasterxml.jackson.databind.json.JsonMapper;

/**
 * Lenient JSON for the CloudStream library's fallback parser.
 *
 * Extractors such as Vidmoly read JavaScript object literals out of pages
 * ({@code sources: [{ file: 'https://...m3u8' }]}). Those literals use single-quoted strings,
 * unquoted field names, and trailing commas, which kotlinx.serialization and Jackson reject by
 * default so {@code tryParseJson} returns null and produces no link. Enabling those three Jackson
 * parser features only widens what the fallback parser accepts; strict JSON parses as before.
 */
public final class JsonCompat {
    private JsonCompat() {}

    /** Called right before {@code MainAPIKt.mapper} is stored (see {@link Agent}). */
    public static JsonMapper lenient(JsonMapper m) {
        m.getFactory().configure(JsonParser.Feature.ALLOW_SINGLE_QUOTES, true);
        m.getFactory().configure(JsonParser.Feature.ALLOW_UNQUOTED_FIELD_NAMES, true);
        m.getFactory().configure(JsonParser.Feature.ALLOW_TRAILING_COMMA, true);
        return m;
    }
}
