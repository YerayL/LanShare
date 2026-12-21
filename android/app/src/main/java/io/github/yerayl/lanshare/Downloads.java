package io.github.yerayl.lanshare;

import java.io.BufferedOutputStream;
import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.Set;
import java.util.TreeSet;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import java.util.zip.Deflater;
import java.util.zip.ZipEntry;
import java.util.zip.ZipOutputStream;

import static io.github.yerayl.lanshare.HttpExchange.Failure;
import static io.github.yerayl.lanshare.Names.checkedPath;
import static java.nio.charset.StandardCharsets.UTF_8;

final class Downloads {
    private static final Pattern RANGE = Pattern.compile("bytes=([0-9]*)-([0-9]*)");
    private static final int BUFFER_SIZE = 65536;

    private Downloads() {}

    static void file(HttpExchange req, Storage fs, String path) throws IOException {
        Storage.Entry file = fs.stat(path);
        if (file.dir) throw new Failure(404, "请选择文件");
        long start = 0, length = file.size;
        int status = 200;
        String extra = HttpExchange.attachment(file.name);
        if (file.size >= 0) {
            extra += "Accept-Ranges: bytes\r\n";
            String range = req.header("range");
            Matcher m = RANGE.matcher(range == null ? "" : range);
            if (m.matches() && !(m.group(1).isEmpty() && m.group(2).isEmpty())) {
                long end = file.size - 1;
                if (m.group(1).isEmpty()) {
                    start = Math.max(0, file.size - Long.parseLong(m.group(2)));
                } else {
                    start = Long.parseLong(m.group(1));
                    if (!m.group(2).isEmpty()) end = Math.min(end, Long.parseLong(m.group(2)));
                }
                if (start > end) {
                    req.begin(416, "application/octet-stream", 0, "Content-Range: bytes */" + file.size + "\r\n");
                    return;
                }
                status = 206;
                length = end - start + 1;
                extra += "Content-Range: bytes " + start + "-" + end + "/" + file.size + "\r\n";
            }
        }
        if (req.head) {
            req.begin(status, "application/octet-stream", length, extra);
            return;
        }
        try (InputStream in = fs.open(path)) {
            byte[] buffer = new byte[BUFFER_SIZE];
            // Some document providers expose pipes. Fall back to reading the prefix.
            while (start > 0) {
                long skipped;
                try {
                    skipped = in.skip(start);
                } catch (IOException notSeekable) {
                    skipped = 0;
                }
                if (skipped <= 0) {
                    skipped = in.read(buffer, 0, (int) Math.min(buffer.length, start));
                    if (skipped <= 0) throw new EOFException();
                }
                start -= skipped;
            }
            OutputStream out = req.begin(status, "application/octet-stream", length, extra);
            copy(in, out, length, buffer);
            HttpExchange.finish(out);
        }
    }

    private static void copy(InputStream in, OutputStream out, long length, byte[] buffer) throws IOException {
        while (length != 0) {
            int max = length < 0 ? buffer.length : (int) Math.min(length, buffer.length);
            int n = in.read(buffer, 0, max);
            if (n == -1) {
                if (length > 0) throw new EOFException();
                break;
            }
            out.write(buffer, 0, n);
            if (length > 0) length -= n;
        }
    }

    private static final class Item {
        final String path, name;
        final Storage.Entry entry;

        Item(String path, String name, Storage.Entry entry) {
            this.path = path;
            this.name = name;
            this.entry = entry;
        }
    }

    private static void add(List<Item> plan, Storage fs, String path, String name, Storage.Entry e)
            throws IOException {
        if (plan.size() >= 2000 || name.length() > 16384) {
            throw new Failure(413, "目录过大或过深，请分批打包");
        }
        plan.add(new Item(path, name, e));
        if (e.dir) {
            String prefix = "/".equals(path) ? path : path + "/";
            for (Storage.Entry child : fs.list(path)) {
                if (Names.visible(child.name)) {
                    add(plan, fs, checkedPath(prefix + child.name), name + "/" + child.name, child);
                }
            }
        }
    }

    private static void checkLegacySize(List<Item> plan) throws Failure {
        // Bound local headers, central directory, descriptors and stored deflate blocks.
        // Old libcore releases cannot write Zip64 and may silently wrap offsets.
        long room = 0xffffffffL - 1024;
        for (Item item : plan) {
            long size = item.entry.dir ? 0 : item.entry.size;
            room -= 512 + 2L * item.name.getBytes(UTF_8).length;
            if (size < 0 || size > room || size + size / 100 > room) {
                throw new Failure(413, "旧版安卓不能打包超大或大小未知的文件，请单独下载");
            }
            room -= size + size / 100;
        }
    }

    static void archive(HttpExchange req, Storage fs, boolean zip64) throws IOException {
        List<String> selected = req.params("p");
        if (selected == null) throw new Failure(400, "请先选择文件");
        if (selected.size() > 200) throw new Failure(413, "每次最多选择 200 项");
        List<Item> plan = new ArrayList<>();
        Set<String> roots = new TreeSet<>(String.CASE_INSENSITIVE_ORDER);
        for (String path : selected) {
            Storage.Entry entry = fs.stat(checkedPath(path));
            String basename = Names.visible(entry.name) ? entry.name : "LanShare";
            String name = basename;
            for (int n = 2; !roots.add(name); n++) {
                int dot = basename.lastIndexOf('.');
                if (dot <= 0 || entry.dir) dot = basename.length();
                name = basename.substring(0, dot) + " (" + n + ")" + basename.substring(dot);
            }
            add(plan, fs, path, name, entry);
        }
        if (!zip64) checkLegacySize(plan);
        String filename = req.param("n", "download.zip");
        if (!Names.visible(filename) || filename.length() > 200) filename = "download.zip";
        if (!filename.toLowerCase(Locale.ROOT).endsWith(".zip")) filename += ".zip";
        OutputStream out = req.begin(200, "application/zip", -1, HttpExchange.attachment(filename));
        if (req.head) return;
        try (ZipOutputStream zip = new ZipOutputStream(new BufferedOutputStream(out, BUFFER_SIZE))) {
            zip.setLevel(Deflater.NO_COMPRESSION);
            byte[] buffer = new byte[BUFFER_SIZE];
            for (Item item : plan) {
                Storage.Entry e = item.entry;
                ZipEntry entry = new ZipEntry(e.dir ? item.name + "/" : item.name);
                if (e.modified > 0) entry.setTime(e.modified);
                zip.putNextEntry(entry);
                if (!e.dir) {
                    try (InputStream in = fs.open(item.path)) {
                        copy(in, zip, e.size, buffer);
                    }
                }
                zip.closeEntry();
            }
        }
        HttpExchange.finish(out);
    }
}
