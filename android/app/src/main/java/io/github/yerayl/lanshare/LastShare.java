package io.github.yerayl.lanshare;

import android.content.ContentResolver;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.UriPermission;
import android.net.Uri;

/** The last successful share, independent of any current picker or form edits. */
final class LastShare {
    private static final int READ = Intent.FLAG_GRANT_READ_URI_PERMISSION;
    private static final int WRITE = Intent.FLAG_GRANT_WRITE_URI_PERMISSION;

    private LastShare() {}

    static SharedPreferences settings(Context context) {
        return context.getSharedPreferences("selection", Context.MODE_PRIVATE);
    }

    static int port(SharedPreferences settings) {
        // Version 2.2 saved "port" before trying to bind, so it may never have worked.
        Object value = settings.getAll().get("lastPort");
        if (value instanceof Integer) {
            int port = (int) value;
            if (port >= 1024 && port <= 65535) return port;
        }
        return ShareServer.DEFAULT_PORT;
    }

    static int grants(ContentResolver resolver, Uri uri) {
        for (UriPermission grant : resolver.getPersistedUriPermissions()) {
            if (uri.equals(grant.getUri()) && grant.isReadPermission()) {
                return READ | (grant.isWritePermission() ? WRITE : 0);
            }
        }
        return 0;
    }

    private static boolean persist(ContentResolver resolver, Uri uri, boolean writable) {
        if (writable) {
            try {
                resolver.takePersistableUriPermission(uri, READ | WRITE);
                return true;
            } catch (SecurityException ignored) { /* Some providers only persist read access. */ }
        }
        try {
            resolver.takePersistableUriPermission(uri, READ);
            return true;
        } catch (SecurityException ignored) {
            return grants(resolver, uri) != 0;
        }
    }

    // Only the service calls this, after validating the document and binding the listener.
    static boolean remember(Context context, Uri uri, boolean single, boolean writable, int port) {
        ContentResolver resolver = context.getContentResolver();
        boolean saved = persist(resolver, uri, !single && writable);
        SharedPreferences prefs = settings(context);
        String previous = prefs.getString("uri", null);
        SharedPreferences.Editor edit = prefs.edit().putInt("lastPort", port)
                .remove("port").remove("name").remove("writable");
        if (saved) {
            edit.putString("uri", uri.toString()).putBoolean("single", single);
        } else {
            // An older, unrelated selection must not silently replace a temporary share.
            edit.remove("uri").remove("single");
        }
        edit.apply();
        if (previous != null && !previous.equals(uri.toString())) {
            Uri old = Uri.parse(previous);
            try {
                int flags = grants(resolver, old);
                if (flags != 0) resolver.releasePersistableUriPermission(old, flags);
            } catch (SecurityException ignored) { /* Already revoked. */ }
        }
        return saved;
    }
}
