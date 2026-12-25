package io.github.yerayl.lanshare;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.BufferedWriter;
import java.io.ByteArrayOutputStream;
import java.io.Closeable;
import java.io.EOFException;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.io.OutputStreamWriter;
import java.net.InetAddress;
import java.net.ProtocolException;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.util.HashSet;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Set;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;

import static io.github.yerayl.lanshare.HttpExchange.Failure;
import static io.github.yerayl.lanshare.Names.checkedPath;
import static java.nio.charset.StandardCharsets.UTF_8;

final class ShareServer implements Closeable {
    static final int DEFAULT_PORT = 18000;
    private final Storage fs;
    private final byte[] html;
    private final String key;
    private final boolean readOnly;
    private final Set<Socket> clients = new HashSet<>();
    private final ThreadPoolExecutor workers = new ThreadPoolExecutor(
            12, 12, 15, TimeUnit.SECONDS, new ArrayBlockingQueue<>(12));
    private ServerSocket listener;
    boolean zip64 = true;
    boolean canTrash = true;

    ShareServer(Storage fs, byte[] html, String key, boolean readOnly) {
        this.fs = fs;
        this.html = html;
        this.key = key == null ? "" : key;
        this.readOnly = readOnly;
        workers.allowCoreThreadTimeOut(true);
    }

    synchronized int start(int port) throws IOException {
        if (listener != null || workers.isShutdown()) throw new IOException("服务已启动或关闭");
        try {
            listener = new ServerSocket(port);
        } catch (IOException unavailable) {
            if (port == 0) throw unavailable;
            // Let the OS choose and bind in one operation, even at the top of the range.
            listener = new ServerSocket(0);
        }
        new Thread(this::acceptLoop, "LanShare").start();
        return listener.getLocalPort();
    }

    private void acceptLoop() {
        while (!listener.isClosed()) {
            try {
                Socket client = listener.accept();
                InetAddress peer = client.getInetAddress();
                if (!peer.isLoopbackAddress() && !(peer.getAddress().length == 4
                        && (peer.isSiteLocalAddress() || peer.isLinkLocalAddress()))) {
                    disconnect(client);
                    continue;
                }
                synchronized (this) {
                    clients.add(client);
                    try {
                        workers.execute(() -> serve(client));
                    } catch (RejectedExecutionException busy) {
                        release(client);
                    }
                }
            } catch (IOException stopped) {
                close();
                return;
            }
        }
    }

    private static void disconnect(Closeable socket) {
        try {
            socket.close();
        } catch (IOException ignored) {
            // Closing the remaining connections still takes priority.
        }
    }

    private synchronized void release(Socket client) {
        clients.remove(client);
        disconnect(client);
    }

    @Override public synchronized void close() {
        if (listener != null) disconnect(listener);
        workers.shutdownNow();
        for (Socket client : clients) disconnect(client);
        clients.clear();
    }

    private void serve(Socket client) {
        try {
            InputStream input = new BufferedInputStream(client.getInputStream(), 32768);
            OutputStream output = new BufferedOutputStream(client.getOutputStream(), 32768);
            while (!client.isClosed()) {
                HttpExchange req = new HttpExchange(output);
                try {
                    client.setSoTimeout(10000);
                    req.read(input, client);
                    client.setSoTimeout(60000);
                    dispatch(req);
                } catch (EOFException | SocketTimeoutException stopped) {
                    break;
                } catch (Exception e) {
                    // A mid-stream failure must close the socket; never append JSON to a file.
                    if (req.committed) break;
                    req.keepAlive = false;
                    Failure failure = describe(e);
                    String error = "{\"ok\":false,\"error\":" + JSONObject.quote(failure.getMessage()) + "}";
                    req.send(failure.status, "application/json; charset=utf-8", error.getBytes(UTF_8));
                }
                output.flush();
                if (!req.keepAlive || req.body.remaining != 0) break;
            }
        } catch (IOException ignored) {
            // Peer disconnected or the service was stopped.
        } finally {
            release(client);
        }
    }

    private static Failure describe(Exception e) {
        if (e instanceof Failure) return (Failure) e;
        if (e instanceof FileNotFoundException) return new Failure(404, "文件或目录不存在");
        if (e instanceof Storage.Conflict) return new Failure(409, "存在同名文件或目录");
        if (e instanceof JSONException || e instanceof ProtocolException || e instanceof IllegalArgumentException) {
            return new Failure(400, "请求格式或名称无效");
        }
        return new Failure(500, "无法操作，请检查手机存储权限和空间");
    }

    private void dispatch(HttpExchange req) throws IOException, JSONException {
        if (!req.post && "/".equals(req.path)) {
            req.send(200, "text/html; charset=utf-8", html);
            return;
        }
        if (!req.post && "/favicon.ico".equals(req.path)) {
            req.send(204, "image/x-icon", new byte[0]);
            return;
        }
        if (!key.isEmpty() && !key.equals(req.param("k", ""))) {
            throw new Failure(403, "请输入正确的访问口令");
        }
        if (req.post) {
            if (readOnly) throw new Failure(403, "只读模式");
            if (!req.path.startsWith("/__api/")) throw new Failure(405, "不支持此方法");
            req.continueUpload();
            switch (req.path) {
                case "/__api/upload": upload(req); return;
                case "/__api/delete":
                    if (!canTrash) throw new Failure(403, "移到回收站需要 Android 7.0 及以上");
                    delete(req, readJson(req));
                    return;
                case "/__api/rename": rename(req, readJson(req)); return;
                default: throw new Failure(404, "接口不存在");
            }
        }
        switch (req.path) {
            case "/__api/list":
                list(req);
                return;
            case "/__api/zip":
                Downloads.archive(req, fs, zip64);
                return;
            case "/f":
                Downloads.file(req, fs, checkedPath(req.param("p", "/f")));
                return;
            default:
                if (req.path.startsWith("/__api/")) throw new Failure(404, "接口不存在");
                Downloads.file(req, fs, checkedPath(req.path));
        }
    }

    private void list(HttpExchange req) throws IOException, JSONException {
        List<Storage.Entry> entries = fs.list(checkedPath(req.param("p", "/")));
        // Emit one row at a time: large folders need no second copy as a JSON tree.
        OutputStream stream = req.begin(200, "application/json; charset=utf-8", -1, "");
        if (req.head) return;
        BufferedWriter out = new BufferedWriter(new OutputStreamWriter(stream, UTF_8));
        out.write("{\"ok\":true,\"readonly\":" + readOnly + ",\"canTrash\":"
                + (canTrash && !readOnly) + ",\"items\":[");
        boolean first = true;
        for (Storage.Entry e : entries) {
            if (!Names.visible(e.name)) continue;
            if (!first) out.write(',');
            first = false;
            out.write(new JSONObject().put("name", e.name).put("dir", e.dir)
                    .put("size", e.size).put("modified", e.modified).toString());
        }
        out.write("]}");
        out.flush();
        HttpExchange.finish(stream);
    }

    private static JSONObject readJson(HttpExchange req) throws IOException, JSONException {
        if (req.body.remaining > (1 << 20)) throw new Failure(413, "请求体过大");
        byte[] data = new byte[(int) req.body.remaining];
        int off = 0;
        while (off < data.length) off += req.body.read(data, off, data.length - off);
        try {
            return new JSONObject(new String(data, UTF_8));
        } catch (StackOverflowError tooDeep) {
            // Older Android JSONTokener versions do not limit nested arrays.
            throw new ProtocolException();
        }
    }

    private void rename(HttpExchange req, JSONObject body) throws IOException, JSONException {
        if (!(body.get("p") instanceof String) || !(body.get("n") instanceof String)) {
            throw new ProtocolException();
        }
        String path = checkedPath(body.getString("p"));
        if ("/".equals(path)) throw new Failure(403, "不能重命名根目录");
        String name = body.getString("n");
        Names.checkName(name);
        fs.rename(path, name);
        req.json(200, new JSONObject().put("ok", true).put("name", name));
    }

    private void delete(HttpExchange req, JSONObject body) throws IOException, JSONException {
        JSONArray paths = body.getJSONArray("paths");
        if (paths.length() == 0) throw new Failure(400, "请先选择文件");
        if (paths.length() > 500) throw new Failure(413, "每次最多移除 500 项");
        for (int i = 0; i < paths.length(); i++) {
            if (!(paths.get(i) instanceof String)) throw new ProtocolException();
        }
        JSONArray deleted = new JSONArray(), failed = new JSONArray();
        for (int i = 0; i < paths.length(); i++) {
            if (Thread.currentThread().isInterrupted()) throw new EOFException();
            String path = paths.getString(i);
            try {
                if ("/".equals(path)) throw new Failure(403, "不能删除根目录");
                fs.trash(checkedPath(path));
                deleted.put(path);
            } catch (IOException e) {
                failed.put(new JSONObject().put("path", path).put("error", describe(e).getMessage()));
            }
        }
        boolean ok = deleted.length() != 0;
        JSONObject result = new JSONObject().put("ok", ok).put("deleted", deleted)
                .put("count", deleted.length()).put("failed", failed);
        if (!ok) result.put("error", "无法移到回收站，需要 Android 7.0 及以上且存储服务支持移动");
        req.json(ok ? 200 : 500, result);
    }

    private static String readRelative(Multipart part) throws IOException {
        ByteArrayOutputStream text = new ByteArrayOutputStream();
        int b;
        while ((b = part.read()) != -1) {
            if (text.size() >= 4096) throw new Failure(413, "子目录路径过长");
            text.write(b);
        }
        return text.toString("UTF-8");
    }

    private void upload(HttpExchange req) throws IOException, JSONException {
        String target = checkedPath(req.param("d", "/"));
        if (!fs.stat(target).dir) throw new Failure(404, "上传目录不存在");
        Multipart parts = new Multipart(req.body, req.header("content-type"));
        JSONArray files = new JSONArray(), failed = new JSONArray();
        Set<String> dirs = new LinkedHashSet<>();
        String rel = "";
        int count = 0, fields = 0;
        while (parts.next()) {
            if (Thread.currentThread().isInterrupted()) throw new EOFException();
            if (++fields > 4000) throw new Failure(413, "表单过大");
            if ("rel".equals(parts.field) && parts.filename == null) {
                rel = readRelative(parts);
            } else if ("f".equals(parts.field) && parts.filename != null) {
                if (count + failed.length() >= 2000) throw new Failure(413, "每次最多上传 2000 个文件");
                String name = parts.filename;
                try {
                    Names.checkName(name);
                    if (!rel.isEmpty()) {
                        String[] segments = rel.split("/", -1);
                        if (segments.length > 32) throw new ProtocolException();
                        for (String segment : segments) Names.checkName(segment);
                    }
                    String saved = fs.upload(target, rel, name, parts);
                    if (count++ < 200) files.put(saved);
                    if (!rel.isEmpty()) {
                        String current = "";
                        for (String segment : rel.split("/")) {
                            current = current.isEmpty() ? segment : current + "/" + segment;
                            if (dirs.size() < 200) dirs.add(current);
                        }
                    }
                } catch (IOException e) {
                    failed.put(name.length() > 200 ? name.substring(0, 200) : name);
                }
                rel = "";
            }
        }
        if (count == 0 && failed.length() == 0) throw new Failure(400, "没有收到文件");
        req.json(200, new JSONObject().put("ok", true).put("count", count)
                .put("files", files).put("failed", failed).put("dirs", new JSONArray(dirs)));
    }
}
