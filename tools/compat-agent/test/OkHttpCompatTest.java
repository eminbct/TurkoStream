import okhttp3.OkHttpClient;

/**
 * Verifies that the compat agent disables OkHttp 5.x Happy Eyeballs ({@code fastFallback})
 * by default in {@code OkHttpClient.Builder.<init>()}, while preserving explicit opt-in.
 */
public class OkHttpCompatTest {
    static int failed = 0;

    static void check(boolean ok, String what) {
        System.out.println((ok ? "PASS " : "FAIL ") + what);
        if (!ok) failed++;
    }

    public static void main(String[] a) {
        OkHttpClient def = new OkHttpClient.Builder().build();
        check(!def.fastFallback(), "OkHttpClient.Builder().build().fastFallback() is false");

        OkHttpClient explicit = new OkHttpClient.Builder().fastFallback(true).build();
        check(explicit.fastFallback(), "explicit fastFallback(true) still works");

        System.out.println(failed == 0 ? "ALL PASS" : failed + " FAILED");
        System.exit(failed == 0 ? 0 : 1);
    }
}
