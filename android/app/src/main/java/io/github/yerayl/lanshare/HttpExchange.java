package io.github.yerayl.lanshare;

import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.ProtocolException;
import java.net.Socket;
import java.net.URLDecoder;
import java.net.URLEncoder;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;

import static java.nio.charset.StandardCharsets.UTF_8;

/** One HTTP/1.x request. A request body can never read into the next request. */
final class HttpExchange {
    private static final int MAX_HEADER = 32768;
    private final OutputStream output;
    private final Map<String, List<String>> query = new HashMap<>();
    private Map<String, String> headers;
    String path;
    boolean post, head, keepAlive, committed;
    Body body;

    HttpExchange(OutputStream output) {
        this.output = output;
    }

    static final class Failure extends IOException {
        final int status;

        Failure(int status, String message) {
            super(message);
            this.status = status;
        }
    }

    static String line(InputStream in, int limit) throws IOException {
        ByteArrayOutputStream bytes = new ByteArrayOutputStream();
        while (bytes.size() < limit) {
            int c = in.read();
            if (c == -1) throw new EOFException();
            if (c == '\r' && in.read() == '\n') return bytes.toString("UTF-8");
            if (c < 32 && c != '\t') throw new ProtocolException();
            bytes.write(c);
        }
        throw new Failure(413, "请求头过长");
    }

    static Map<String, String> headers(InputStream in) throws IOException {
        Map<String, String> fields = new HashMap<>();
        int limit = MAX_HEADER;
        while (true) {
            String row = line(in, limit);
            if (row.isEmpty()) return fields;
            limit -= row.length() + 2;
            int colon = row.indexOf(':');
            if (colon <= 0 || fields.size() >= 100) throw new ProtocolException();
            String name = row.substring(0, colon).toLowerCase(Locale.US);
            if (!name.equals(name.trim())) throw new ProtocolException();
            if (fields.put(name, row.substring(colon + 1).trim()) != null
                    && ("host".equals(name) || "content-length".equals(name)
                    || "origin".equals(name))) throw new ProtocolException();
        }
    }

    void read(InputStream in, Socket client) throws IOException {
        String[] request = line(in, MAX_HEADER).split(" ");
        if (request.length != 3 || !request[1].startsWith("/") ||
                !("HTTP/1.1".equals(request[2]) || "HTTP/1.0".equals(request[2]))) {
            throw new ProtocolException();
        }
        head = "HEAD".equals(request[0]);
        post = "POST".equals(request[0]);
        if (!head && !post && !"GET".equals(request[0])) throw new Failure(405, "不支持此方法");
        parseTarget(request[1]);
        headers = headers(in);
        checkOrigin(client);
        if (header("transfer-encoding") != null) throw new Failure(400, "请提供 Content-Length");
        String length = header("content-length");
        if (post && length == null) throw new Failure(411, "缺少 Content-Length");
        long size = length == null ? 0 : Long.parseLong(length);
        if (size < 0 || (!post && size != 0)) throw new ProtocolException();
        body = new Body(in, size);
        keepAlive = "HTTP/1.1".equals(request[2]) && !"close".equalsIgnoreCase(header("connection"));
    }

    // Only advertise literal local addresses. Arbitrary DNS names permit DNS rebinding.
    private void checkOrigin(Socket client) throws Failure {
        String host = header("host");
        String port = ":" + client.getLocalPort();
        String ip = client.getLocalAddress().getHostAddress();
        if (ip.contains(":")) ip = "[" + ip + "]";
        boolean local = client.getLocalAddress().isLoopbackAddress();
        if (!(ip + port).equalsIgnoreCase(host)
                && !(local && (("localhost" + port).equalsIgnoreCase(host) ||
                ("[::1]" + port).equalsIgnoreCase(host)))
                && !(client.getLocalPort() == 80 && ip.equalsIgnoreCase(host))) {
            throw new Failure(403, "请通过手机显示的地址访问");
        }
        if (!post && path.equals("/")) return;
        String origin = header("origin");
        if ("cross-site".equalsIgnoreCase(header("sec-fetch-site"))
                || (origin != null && !("http://" + host).equalsIgnoreCase(origin))
                || (post && origin == null && !"1".equals(header("x-lanshare")))) {
            throw new Failure(403, "禁止跨站访问");
        }
    }

    void continueUpload() throws IOException {
        if ("100-continue".equalsIgnoreCase(header("expect"))) {
            output.write("HTTP/1.1 100 Continue\r\n\r\n".getBytes(UTF_8));
            output.flush();
        }
    }

    private void parseTarget(String target) throws IOException {
        int sep = target.indexOf('?');
        String rawPath = sep == -1 ? target : target.substring(0, sep);
        path = URLDecoder.decode(rawPath.replace("+", "%2B"), "UTF-8");
        if (sep == -1) return;
        for (String pair : target.substring(sep + 1).split("&")) {
            int eq = pair.indexOf('=');
            if (eq < 0) continue;
            String key = URLDecoder.decode(pair.substring(0, eq), "UTF-8");
            List<String> values = query.get(key);
            if (values == null) {
                values = new ArrayList<>();
                query.put(key, values);
            }
            values.add(URLDecoder.decode(pair.substring(eq + 1), "UTF-8"));
        }
    }

    String header(String name) {
        return headers.get(name);
    }

    List<String> params(String name) {
        return query.get(name);
    }

    String param(String name, String fallback) {
        List<String> values = params(name);
        return values == null ? fallback : values.get(0);
    }

    void json(int status, JSONObject result) throws IOException {
        send(status, "application/json; charset=utf-8", result.toString().getBytes(UTF_8));
    }

    void send(int status, String type, byte[] bytes) throws IOException {
        begin(status, type, bytes.length, "");
        if (!head) output.write(bytes);
    }

    static String attachment(String name) throws IOException {
        String fallback = name.replaceAll("[^a-zA-Z0-9._-]", "_");
        String encoded = URLEncoder.encode(name, "UTF-8").replace("+", "%20");
        return "Content-Disposition: attachment; filename=\"" + fallback
                + "\"; filename*=UTF-8''" + encoded + "\r\n";
    }

    private static String reason(int code) {
        switch (code) {
            case 200: return "OK";
            case 204: return "No Content";
            case 206: return "Partial Content";
            case 400: return "Bad Request";
            case 403: return "Forbidden";
            case 404: return "Not Found";
            case 405: return "Method Not Allowed";
            case 409: return "Conflict";
            case 411: return "Length Required";
            case 413: return "Payload Too Large";
            case 416: return "Range Not Satisfiable";
            default: return "Internal Server Error";
        }
    }

    OutputStream begin(int status, String type, long length, String extra) throws IOException {
        committed = true;
        String framing = length < 0 ? "Transfer-Encoding: chunked\r\n"
                : "Content-Length: " + length + "\r\n";
        String fields = "HTTP/1.1 " + status + " " + reason(status) + "\r\n"
                + "Content-Type: " + type + "\r\n" + framing + extra
                + "Cache-Control: no-store\r\nReferrer-Policy: same-origin\r\n"
                + "X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\n"
                + "Connection: " + (keepAlive ? "keep-alive" : "close") + "\r\n\r\n";
        output.write(fields.getBytes(UTF_8));
        return length < 0 ? new Chunked(output) : output;
    }

    /** Finish explicitly only after successful transfers. A missing final chunk signals truncation. */
    static void finish(OutputStream stream) throws IOException {
        if (stream instanceof Chunked) ((Chunked) stream).out.write("0\r\n\r\n".getBytes(UTF_8));
    }

    private static final class Chunked extends OutputStream {
        private final OutputStream out;
        Chunked(OutputStream out) { this.out = out; }

        @Override public void write(int b) throws IOException {
            write(new byte[] {(byte) b}, 0, 1);
        }

        @Override public void write(byte[] b, int off, int len) throws IOException {
            if (len == 0) return;
            out.write((Integer.toHexString(len) + "\r\n").getBytes(UTF_8));
            out.write(b, off, len);
            out.write('\r');
            out.write('\n');
        }
    }

    static final class Body extends InputStream {
        private final InputStream in;
        long remaining;

        Body(InputStream in, long length) {
            this.in = in;
            remaining = length;
        }

        @Override public int read() throws IOException {
            if (remaining == 0) return -1;
            int b = in.read();
            if (b < 0) throw new EOFException();
            remaining--;
            return b;
        }

        @Override public int read(byte[] b, int off, int len) throws IOException {
            if (len == 0) return 0;
            if (remaining == 0) return -1;
            int n = in.read(b, off, (int) Math.min(len, remaining));
            if (n < 0) throw new EOFException();
            remaining -= n;
            return n;
        }
    }
}
