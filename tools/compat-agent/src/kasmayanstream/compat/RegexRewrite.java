package kasmayanstream.compat;

import java.nio.CharBuffer;
import java.util.ArrayList;
import java.util.BitSet;
import java.util.List;
import java.util.concurrent.ConcurrentHashMap;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * Android compatibility for regular expressions.
 *
 * Android's regex engine (ICU) matches iteratively; java.util.regex recurses once per iteration of a
 * group loop such as {@code (?:[^"\\]|\\.)*}, so a plugin pattern that works on Android throws
 * StackOverflowError on a JVM when the input is a few thousand characters long (JSON strings embedded
 * in a page). Making such a loop possessive removes the per-iteration backtracking state, but changes
 * what matches in general. It is applied only when it provably cannot:
 *
 *  - every alternative starts with one mandatory character atom and continues with fixed-width
 *    atoms only (no quantifiers, groups or anchors), so each iteration is decided by its first char;
 *  - the first-char sets of the alternatives are pairwise disjoint (one way to parse the loop);
 *  - the atom that follows the loop (possibly after closing plain groups) is mandatory and its
 *    char set is disjoint from every alternative's first-char set, so the continuation cannot
 *    succeed at an earlier iteration boundary and giving iterations back would never help.
 *
 * Anything else is returned unchanged.
 */
public final class RegexRewrite {
    private RegexRewrite() {}

    private static final int RISKY_FLAGS = Pattern.CASE_INSENSITIVE | Pattern.COMMENTS | Pattern.LITERAL | Pattern.UNICODE_CASE | Pattern.CANON_EQ;
    private static final ConcurrentHashMap<String, String> CACHE = new ConcurrentHashMap<>();
    private static final ConcurrentHashMap<String, BitSet> CHAR_CACHE = new ConcurrentHashMap<>();

    /** Drop-in for {@link Pattern#compile(String)}. */
    public static Pattern compile(String regex) {
        return compile(regex, 0);
    }

    /** Drop-in for {@link Pattern#compile(String, int)}. */
    public static Pattern compile(String regex, int flags) {
        String r = regex;
        try {
            r = rewrite(regex, flags);
        } catch (RuntimeException | StackOverflowError e) {
            r = regex; // analysis problems never change behaviour
        }
        return Pattern.compile(r, flags);
    }

    public static String rewrite(String p, int flags) {
        if (p == null || (flags & RISKY_FLAGS) != 0 || p.indexOf("(?:") < 0 || p.indexOf('|') < 0) return p;
        if (CACHE.size() > 4096) CACHE.clear();
        return CACHE.computeIfAbsent(flags + ":" + p, k -> rewriteUncached(p, flags));
    }

    private static String rewriteUncached(String p, int flags) {
        StringBuilder out = null;
        int copied = 0;
        int n = p.length();
        for (int i = 0; i < n; ) {
            char c = p.charAt(i);
            if (c == '\\') { i += 2; continue; }
            if (c == '[') { i = classEnd(p, i); if (i < 0) return p; continue; }
            // inline flags such as (?i) change what atoms match: not modelled
            if (c == '(' && p.startsWith("(?", i) && i + 2 < n && (Character.isLetter(p.charAt(i + 2)) || p.charAt(i + 2) == '-')) return p;
            if (c == '(' && p.startsWith("(?:", i)) {
                int plus = possessiveAt(p, i, flags);
                if (plus >= 0) {
                    if (out == null) out = new StringBuilder(n + 8);
                    out.append(p, copied, plus).append('+');
                    copied = plus;
                }
            }
            i++;
        }
        if (out == null) return p;
        return out.append(p, copied, n).toString();
    }

    /** Index just after the loop quantifier of the group at {@code open}, where '+' may be inserted; -1 if unsafe. */
    private static int possessiveAt(String p, int open, int flags) {
        int n = p.length();
        List<int[]> heads = new ArrayList<>(); // [start,end) of each alternative's first atom
        int i = open + 3;
        boolean first = true;
        while (true) {
            if (i >= n) return -1;
            char c = p.charAt(i);
            if (c == '|') {
                if (first) return -1; // empty alternative
                first = true;
                i++;
                continue;
            }
            if (c == ')') {
                if (first) return -1;
                break;
            }
            int e = atomEnd(p, i);
            if (e < 0 || e >= n) return -1;
            char q = p.charAt(e);
            if (q == '*' || q == '+' || q == '?' || q == '{') return -1; // variable width inside the loop
            if (first) heads.add(new int[] {i, e});
            first = false;
            i = e;
        }
        int close = i;
        if (close + 1 >= n) return -1;
        char qc = p.charAt(close + 1);
        if (qc != '*' && qc != '+') return -1;
        int after = close + 2;
        if (after < n && (p.charAt(after) == '?' || p.charAt(after) == '+')) return -1; // already lazy/possessive
        // The atom that follows the loop; plain group ends are skipped.
        int j = after;
        while (j < n && p.charAt(j) == ')') {
            if (j + 1 < n && "*+?{".indexOf(p.charAt(j + 1)) >= 0) return -1;
            j++;
        }
        if (j >= n) return -1;
        int ne = atomEnd(p, j);
        if (ne < 0) return -1;
        if (ne < n && (p.charAt(ne) == '*' || p.charAt(ne) == '?' || p.charAt(ne) == '{')) return -1; // may be optional

        BitSet union = new BitSet(65536);
        for (int[] h : heads) {
            BitSet s = charSet(p.substring(h[0], h[1]), flags);
            if (s == null || s.isEmpty() || s.intersects(union)) return -1;
            union.or(s);
        }
        BitSet next = charSet(p.substring(j, ne), flags);
        if (next == null || next.isEmpty() || next.intersects(union)) return -1;
        return close + 2;
    }

    /** All BMP chars a single atom matches; cached and allocation-free per char. */
    private static BitSet charSet(String atom, int flags) {
        if (CHAR_CACHE.size() > 2048) CHAR_CACHE.clear();
        return CHAR_CACHE.computeIfAbsent(flags + ":" + atom, k -> {
            Pattern a = Pattern.compile(atom, flags);
            BitSet s = new BitSet(65536);
            char[] ch = new char[1];
            CharBuffer buf = CharBuffer.wrap(ch);
            Matcher m = a.matcher(buf);
            for (int c = 0; c < 65536; c++) {
                if (c >= 0xD800 && c <= 0xDFFF) continue;
                ch[0] = (char) c;
                m.reset();
                if (m.matches()) s.set(c);
            }
            return s;
        });
    }

    /** End of the single-char atom at i (literal, simple escape, '.', class), or -1 when it is not one. */
    private static int atomEnd(String p, int i) {
        char c = p.charAt(i);
        if (c == '\\') return escEnd(p, i);
        if (c == '[') return classEnd(p, i);
        if ("()|*+?{}^$".indexOf(c) >= 0) return -1;
        if (Character.isHighSurrogate(c)) return -1;
        return i + 1;
    }

    /** Escapes that stand for exactly one char: \\x for punctuation, \d \D \s \S \w \W \t \n \r \f. */
    private static int escEnd(String p, int i) {
        if (i + 1 >= p.length()) return -1;
        char e = p.charAt(i + 1);
        if ("dDsSwWtnrf".indexOf(e) >= 0) return i + 2;
        if (!Character.isLetterOrDigit(e) && !Character.isHighSurrogate(e)) return i + 2;
        return -1;
    }

    private static int classEnd(String p, int i) {
        int n = p.length();
        int depth = 0;
        int k = i;
        while (k < n) {
            char c = p.charAt(k);
            if (c == '\\') { k += 2; continue; }
            if (c == '[') {
                depth++;
                k++;
                if (k < n && p.charAt(k) == '^') k++;
                if (k < n && p.charAt(k) == ']') k++; // leading ']' is a literal
                continue;
            }
            if (c == ']') {
                depth--;
                k++;
                if (depth == 0) return k;
                continue;
            }
            k++;
        }
        return -1;
    }
}
