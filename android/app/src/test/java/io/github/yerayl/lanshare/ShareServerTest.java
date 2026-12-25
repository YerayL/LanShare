package io.github.yerayl.lanshare;

import org.json.JSONObject;
import org.junit.After;
import org.junit.Test;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.URL;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Random;
import java.util.zip.ZipEntry;
import java.util.zip.ZipInputStream;

import static java.nio.charset.StandardCharsets.UTF_8;
import static org.junit.Assert.*;

/** Uses a real loopback socket and a deterministic document provider substitute. */
public class ShareServerTest {
    private final Store store = new Store();
    private ShareServer server;
    private int port;
    private HttpURLConnection connection;
    private byte[] body;

    private static byte[] read(InputStream in) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        byte[] buffer = new byte[8000];
        int n;
        while ((n = in.read(buffer)) != -1) out.write(buffer, 0, n);
        return out.toByteArray();
    }

    private static final class Store implements Storage {
        final Map<String, byte[]> files = new HashMap<>();

        Store() {
            files.put("/a.txt", "0123456789".getBytes(UTF_8));
            files.put("/空.txt", new byte[0]);
            files.put("/sub/a.txt", "another".getBytes(UTF_8));
            files.put("/.lanshare_trash", "private".getBytes(UTF_8));
            files.put("/stream", "stream".getBytes(UTF_8));
        }

        @Override public Entry stat(String path) throws IOException {
            if ("/".equals(path)) return new Entry("root", true, 0, 0);
            if ("/sub".equals(path)) return new Entry("sub", true, 0, 0);
            if (!files.containsKey(path)) throw new FileNotFoundException();
            int size = "/stream".equals(path) ? -1 : files.get(path).length;
            return new Entry(path.substring(path.lastIndexOf('/') + 1), false, size, 1);
        }

        @Override public List<Entry> list(String path) throws IOException {
            List<Entry> entries = new ArrayList<>();
            if ("/".equals(path)) entries.add(stat("/sub"));
            String prefix = "/".equals(path) ? "/" : path + "/";
            for (String key : files.keySet()) {
                if (key.startsWith(prefix) && key.indexOf('/', prefix.length()) == -1) entries.add(stat(key));
            }
            return entries;
        }

        @Override public InputStream open(String path) {
            return new ByteArrayInputStream(files.get(path));
        }

        @Override public String upload(String dir, String rel, String name, InputStream data) throws IOException {
            String prefix = (dir.equals("/") ? "/" : dir + "/") + (rel.isEmpty() ? "" : rel + "/");
            if (files.containsKey(prefix + name)) name = name + " (2)";
            files.put(prefix + name, read(data));
            return name;
        }

        @Override public void rename(String path, String name) throws IOException {
            stat(path);
            if (files.containsKey("/" + name)) throw new Conflict("duplicate");
            files.put("/" + name, files.remove(path));
        }

        @Override public void trash(String path) throws IOException {
            stat(path);
            files.remove(path);
        }
    }

    private void start(boolean readOnly, String key) throws IOException {
        server = new ShareServer(store, "HTML".getBytes(UTF_8), key, readOnly);
        port = server.start(0);
    }

    @After public void stop() {
        if (server != null) server.close();
    }

    private int request(String method, String path, String range, String type, byte[] data) throws IOException {
        connection = (HttpURLConnection) new URL("http://127.0.0.1:" + port + path).openConnection();
        connection.setConnectTimeout(5000);
        connection.setReadTimeout(5000);
        connection.setRequestMethod(method);
        if (range != null) connection.setRequestProperty("Range", range);
        if (data != null) {
            connection.setDoOutput(true);
            connection.setRequestProperty("Content-Type", type);
            connection.setRequestProperty("X-LanShare", "1");
            connection.setFixedLengthStreamingMode(data.length);
            try (OutputStream out = connection.getOutputStream()) {
                out.write(data);
            }
        }
        int status = connection.getResponseCode();
        try (InputStream in = status >= 400 ? connection.getErrorStream() : connection.getInputStream()) {
            body = in == null ? new byte[0] : read(in);
        }
        return status;
    }

    private int get(String path) throws IOException {
        return request("GET", path, null, null, null);
    }

    private int post(String path, String json) throws IOException {
        return request("POST", "/__api/" + path, null, "application/json", json.getBytes(UTF_8));
    }

    @Test public void authAndReadOnly() throws Exception {
        start(true, "+& ");
        assertEquals(200, get("/"));
        assertEquals("HTML", new String(body, UTF_8));
        assertEquals(403, get("/__api/list"));
        assertEquals(403, get("/a.txt?k=no"));
        assertEquals(403, get("/__api/zip?p=/"));
        assertEquals(200, get("/__api/list?k=%2B%26%20"));
        assertTrue(new JSONObject(new String(body, UTF_8)).getBoolean("readonly"));
        assertFalse(new String(body, UTF_8).contains(".lanshare_trash"));
        for (String op : Arrays.asList("upload", "rename", "delete")) {
            assertEquals(403, post(op + "?k=%2B%26%20", "{}"));
        }
    }

    @Test public void pathsAndMutations() throws Exception {
        start(false, "");
        for (String bad : Arrays.asList("/../x", "/%2E%2e/x", "/%00", "/%5C", "/.LANSHARE_TRASH")) {
            assertEquals(403, get("/f?p=" + bad));
            assertEquals(403, get("/__api/list?p=" + bad));
            assertEquals(403, get("/__api/zip?p=" + bad));
        }
        assertEquals(400, post("rename", "{\"p\":\"/a.txt\",\"n\":null}"));
        assertEquals(400, post("delete", "{\"paths\":[\"/a.txt\",null]}"));
        assertEquals(400, post("rename", "{\"p\":\"/a.txt\",\"n\":\"../x\"}"));
        assertEquals(409, post("rename", "{\"p\":\"/a.txt\",\"n\":\"空.txt\"}"));
        assertEquals(200, post("rename", "{\"p\":\"/a.txt\",\"n\":\"new\"}"));
        assertEquals(404, get("/a.txt"));
        assertEquals(200, get("/new"));
        assertEquals(200, post("delete", "{\"paths\":[\"/new\",\"/\",\"/.lanshare_trash\"]}"));
        assertEquals(2, new JSONObject(new String(body, UTF_8)).getJSONArray("failed").length());
        assertEquals(404, get("/new"));
        assertTrue(store.files.containsKey("/.lanshare_trash"));
    }

    @Test public void headRangeAndUnknownSize() throws Exception {
        start(false, null);
        assertEquals(200, request("HEAD", "/a.txt", null, null, null));
        assertEquals(10, connection.getContentLength());
        assertEquals(0, body.length);
        for (String range : Arrays.asList("bytes=7-", "bytes=-3", "bytes=7-99")) {
            assertEquals(206, request("GET", "/f?p=/a.txt", range, null, null));
            assertEquals("bytes 7-9/10", connection.getHeaderField("Content-Range"));
            assertEquals("789", new String(body, UTF_8));
        }
        assertEquals(416, request("GET", "/a.txt", "bytes=10-", null, null));
        assertEquals("bytes */10", connection.getHeaderField("Content-Range"));
        assertEquals(200, get("/%E7%A9%BA.txt"));
        assertEquals(0, body.length);
        assertTrue(connection.getHeaderField("Content-Disposition").contains("UTF-8''%E7%A9%BA.txt"));
        assertEquals(200, get("/stream"));
        assertEquals("chunked", connection.getHeaderField("Transfer-Encoding"));
        assertEquals("stream", new String(body, UTF_8));
    }

    @Test public void zipAndLegacyLimit() throws Exception {
        start(false, null);
        assertEquals(200, get("/__api/zip?p=/a.txt&p=/sub/a.txt&p=/sub&n=one"));
        assertTrue(connection.getHeaderField("Content-Disposition").contains("one.zip"));
        Map<String, String> contents = new HashMap<>();
        try (ZipInputStream zip = new ZipInputStream(new ByteArrayInputStream(body))) {
            ZipEntry entry;
            while ((entry = zip.getNextEntry()) != null) {
                contents.put(entry.getName(), new String(read(zip), UTF_8));
            }
        }
        assertEquals("0123456789", contents.get("a.txt"));
        assertEquals("another", contents.get("a (2).txt"));
        assertEquals("another", contents.get("sub/a.txt"));
        assertEquals("", contents.get("sub/"));
        server.close();
        server = new ShareServer(store, new byte[0], "", false);
        server.canTrash = server.zip64 = false;
        port = server.start(0);
        assertEquals(200, get("/__api/list"));
        assertFalse(new JSONObject(new String(body, UTF_8)).getBoolean("canTrash"));
        assertEquals(403, post("delete", "{\"paths\":[\"/a.txt\"]}"));
        assertEquals(200, get("/__api/zip?p=/a.txt"));
        assertEquals(413, get("/__api/zip?p=/stream"));
    }

    private static final String TYPE = "multipart/form-data; boundary=\"data\"";

    private static void part(ByteArrayOutputStream out, String name, byte[] data) throws IOException {
        String header = "--data\r\nContent-Disposition: form-data; name=\""
                + (name == null ? "rel" : "f\"; filename=\"" + name) + "\"\r\n\r\n";
        out.write(header.getBytes(UTF_8));
        out.write(data);
        out.write("\r\n".getBytes(UTF_8));
    }

    @Test public void uploadFoldersBinaryDuplicateAndInvalidRelativePath() throws Exception {
        start(false, "");
        byte[] data = new byte[2 * 1024 * 1024 + 11];
        new Random(42).nextBytes(data);
        byte[] lookalike = "\r\n--dataXX".getBytes(UTF_8);
        System.arraycopy(lookalike, 0, data, 65532, lookalike.length);
        ByteArrayOutputStream fields = new ByteArrayOutputStream();
        part(fields, null, "一/二".getBytes(UTF_8));
        part(fields, "x;y.bin", data);
        part(fields, null, "../out".getBytes(UTF_8));
        part(fields, "bad", new byte[0]);
        part(fields, "a.txt", new byte[0]);
        fields.write("--data--\r\n".getBytes(UTF_8));
        assertEquals(200, request("POST", "/__api/upload?d=/", null, TYPE, fields.toByteArray()));
        JSONObject result = new JSONObject(new String(body, UTF_8));
        assertEquals(2, result.getInt("count"));
        assertEquals("bad", result.getJSONArray("failed").get(0));
        assertEquals(2, result.getJSONArray("dirs").length());
        assertArrayEquals(data, store.files.get("/一/二/x;y.bin"));
        assertEquals(0, store.files.get("/a.txt (2)").length);
        assertEquals(10, store.files.get("/a.txt").length);
        assertFalse(store.files.containsKey("/bad"));
    }

    @Test public void splitBoundariesAndTruncation() throws Exception {
        ByteArrayOutputStream fields = new ByteArrayOutputStream();
        byte[] data = "\r\n--dataX\r\n--data__\r\r\n123".getBytes(UTF_8);
        part(fields, "a", data);
        part(fields, "b", data);
        byte[] truncated = fields.toByteArray();
        fields.write("--data--\r\n".getBytes(UTF_8));
        for (int size = 1; size < 60; size++) {
            final int packet = size;
            Multipart parts = new Multipart(new ByteArrayInputStream(fields.toByteArray()) {
                @Override public int read(byte[] b, int offset, int length) {
                    return super.read(b, offset, Math.min(packet, length));
                }
            }, TYPE);
            for (String name : Arrays.asList("a", "b")) {
                assertTrue(parts.next());
                assertEquals(name, parts.filename);
                assertArrayEquals(data, read(parts));
            }
            assertFalse(parts.next());
        }
        Multipart broken = new Multipart(new ByteArrayInputStream(truncated), TYPE);
        assertTrue(broken.next());
        assertTrue(broken.next());
        assertThrows(IOException.class, () -> read(broken));
    }

    @Test public void hostAndOriginChecks() throws Exception {
        start(false, "");
        String valid = "127.0.0.1:" + port;
        for (String headers : Arrays.asList("Host: test.invalid:" + port, "Host: " + valid,
                "Host: " + valid + "\r\nOrigin: http://other.invalid\r\nX-LanShare: 1")) {
            try (Socket client = new Socket("127.0.0.1", port)) {
                client.setSoTimeout(3000);
                client.getOutputStream().write(("POST /__api/delete HTTP/1.1\r\n" + headers
                        + "\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").getBytes(UTF_8));
                assertTrue(HttpExchange.line(client.getInputStream(), 256).startsWith("HTTP/1.1 403"));
            }
        }
    }

    @Test public void occupiedPortAndShutdown() throws Exception {
        try (ServerSocket busy = new ServerSocket(0)) {
            server = new ShareServer(store, new byte[0], "", true);
            port = server.start(busy.getLocalPort());
            assertTrue(port > 0 && port <= 65535);
            assertNotEquals(busy.getLocalPort(), port);
            try (Socket client = new Socket("127.0.0.1", port)) {
                client.setSoTimeout(3000);
                String head = "HEAD /a.txt HTTP/1.1\r\nHost: 127.0.0.1:" + port + "\r\n\r\n";
                for (int n = 0; n < 3; n++) {
                    client.getOutputStream().write(head.getBytes(UTF_8));
                    assertTrue(HttpExchange.line(client.getInputStream(), 256).startsWith("HTTP/1.1 200"));
                    assertEquals("10", HttpExchange.headers(client.getInputStream()).get("content-length"));
                }
                server.close();
                assertEquals(-1, client.getInputStream().read());
            }
        }
    }
}
