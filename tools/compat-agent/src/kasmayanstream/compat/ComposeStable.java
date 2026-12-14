package kasmayanstream.compat;

import java.lang.reflect.Field;
import java.lang.reflect.Modifier;

/**
 * Compose compiler ABI: every class compiled with the Compose plugin gets
 * {@code public static final int $stable}, and a subclass of a class from another module
 * initialises its own as {@code $stable = Parent.$stable}. Plugins built that way (ShowBox v17:
 * {@code SuperStreamPlugin extends Plugin}) then fail with NoSuchFieldError against our
 * CloudStream API classes, which are not Compose-compiled. {@link Agent} sends such cross-class
 * reads here: the real value if the owner declares the field, otherwise 0 ("stable"). The value
 * only steers Compose recomposition, which never runs in the engine.
 */
public final class ComposeStable {
    private ComposeStable() {}

    public static int of(Class<?> owner) {
        try {
            Field f = owner.getDeclaredField("$stable");
            if (Modifier.isStatic(f.getModifiers()) && f.getType() == int.class) return f.getInt(null);
        } catch (ReflectiveOperationException | RuntimeException e) {
            // field missing or inaccessible: fall through
        }
        return 0;
    }
}
