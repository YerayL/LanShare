package io.github.yerayl.lanshare;

import java.net.ProtocolException;

final class Names {
    static final String TRASH = ".lanshare_trash";

    private Names() {}

    static boolean visible(String name) {
        if (name == null || name.isEmpty() || name.equals(".") || name.equals("..")
                || TRASH.equalsIgnoreCase(name)) return false;
        for (int i = 0; i < name.length(); i++) {
            char c = name.charAt(i);
            if (c < 32 || c == '/' || c == '\\' || c == ':') return false;
        }
        return true;
    }

    static void checkName(String name) throws ProtocolException {
        if (!visible(name) || !name.equals(name.trim()) || name.endsWith(".")
                || name.codePointCount(0, name.length()) > 200
                || name.matches("(?s).*[<>\"|?*].*")) {
            throw new ProtocolException("名称无效或过长");
        }
    }

    static String checkedPath(String path) throws HttpExchange.Failure {
        if ("/".equals(path)) return path;
        if (path != null && path.startsWith("/") && path.length() < 16384) {
            String[] parts = path.substring(1).split("/", -1);
            boolean valid = parts.length <= 128;
            for (String part : parts) valid &= visible(part);
            if (valid) return path;
        }
        throw new HttpExchange.Failure(403, "路径无效");
    }
}
