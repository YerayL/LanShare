package io.github.yerayl.lanshare;

import java.io.IOException;
import java.io.InputStream;
import java.util.List;

/** Paths are relative to a virtual directory named /, even for a single-file grant. */
interface Storage {
    final class Entry {
        final String name;
        final boolean dir;
        final long size;     // -1 when the provider cannot report a size
        final long modified; // milliseconds since epoch, 0 when unavailable

        Entry(String name, boolean dir, long size, long modified) {
            this.name = name;
            this.dir = dir;
            this.size = size;
            this.modified = modified;
        }
    }

    final class Conflict extends IOException {
        Conflict(String message) {
            super(message);
        }
    }

    Entry stat(String path) throws IOException;
    List<Entry> list(String path) throws IOException;
    InputStream open(String path) throws IOException;
    String upload(String dir, String rel, String name, InputStream data) throws IOException;
    void rename(String path, String name) throws IOException;
    void trash(String path) throws IOException;
}
