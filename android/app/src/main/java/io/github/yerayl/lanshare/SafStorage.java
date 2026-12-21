package io.github.yerayl.lanshare;

import static io.github.yerayl.lanshare.Names.checkName;
import static io.github.yerayl.lanshare.Names.visible;

import android.content.ContentResolver;
import android.database.Cursor;
import android.net.Uri;
import android.os.Build;
import android.provider.DocumentsContract;
import android.provider.DocumentsContract.Document;
import android.provider.OpenableColumns;
import android.webkit.MimeTypeMap;

import java.io.FileNotFoundException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.ProtocolException;
import java.text.SimpleDateFormat;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Date;
import java.util.List;
import java.util.Locale;
import java.util.Set;
import java.util.TreeSet;

/** The picker grant is the entire namespace. Never construct document IDs from web paths. */
final class SafStorage implements Storage {
    private static final String[] COLUMNS = {
            Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME, Document.COLUMN_MIME_TYPE,
            Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED, Document.COLUMN_FLAGS
    };
    private final ContentResolver resolver;
    private final Uri root;
    private final boolean single;

    private static final class Node {
        final Uri uri;
        final Entry entry;
        final int flags;

        Node(Uri uri, Entry entry, int flags) {
            this.uri = uri;
            this.entry = entry;
            this.flags = flags;
        }
    }

    SafStorage(ContentResolver resolver, Uri uri, boolean single) throws IOException {
        this.resolver = resolver;
        this.single = single;
        if (uri == null || !ContentResolver.SCHEME_CONTENT.equals(uri.getScheme())) {
            throw new IOException("请重新选择共享内容");
        }
        root = checked(() -> single ? uri : DocumentsContract.buildDocumentUriUsingTree(
                uri, DocumentsContract.getTreeDocumentId(uri)));
        stat("/");
    }

    private interface Operation<T> {
        T run() throws IOException;
    }

    // A revoked grant or a crashed provider may raise unchecked platform exceptions.
    private static <T> T checked(Operation<T> operation) throws IOException {
        try {
            return operation.run();
        } catch (RuntimeException e) {
            throw new IOException("无法访问所选内容，请检查权限或重新选择", e);
        }
    }

    private Cursor query(Uri uri, String... columns) throws IOException {
        Cursor cursor = Build.VERSION.SDK_INT >= 26
                ? resolver.query(uri, columns, null, null)
                : resolver.query(uri, columns, null, null, null);
        if (cursor == null) throw new IOException("存储服务无响应");
        return cursor;
    }

    private static long number(Cursor cursor, String column, long fallback) {
        int i = cursor.getColumnIndex(column);
        return i < 0 || cursor.isNull(i) ? fallback : cursor.getLong(i);
    }

    private static String name(Cursor cursor) {
        return cursor.getString(cursor.getColumnIndexOrThrow(OpenableColumns.DISPLAY_NAME));
    }

    private static Entry entry(Cursor cursor, boolean single) {
        boolean dir = !single && Document.MIME_TYPE_DIR.equals(
                cursor.getString(cursor.getColumnIndexOrThrow(Document.COLUMN_MIME_TYPE)));
        return new Entry(name(cursor), dir, number(cursor, OpenableColumns.SIZE, -1),
                number(cursor, Document.COLUMN_LAST_MODIFIED, 0));
    }

    private Node document(Uri uri) throws IOException {
        String[] columns = single
                ? new String[] {OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE} : COLUMNS;
        try (Cursor cursor = query(uri, columns)) {
            if (!cursor.moveToFirst()) throw new FileNotFoundException("共享内容不存在");
            Entry entry = entry(cursor, single);
            if (entry.name == null || (single && !visible(entry.name))) {
                throw new IOException("无法共享此名称");
            }
            return new Node(uri, entry, (int) number(cursor, Document.COLUMN_FLAGS, 0));
        }
    }

    private Cursor children(Node parent, String... columns) throws IOException {
        if (!parent.entry.dir) throw new FileNotFoundException("目录不存在");
        return query(DocumentsContract.buildChildDocumentsUriUsingTree(root,
                DocumentsContract.getDocumentId(parent.uri)), columns);
    }

    private Node child(Node parent, String name) throws IOException {
        Node found = null;
        try (Cursor cursor = children(parent, COLUMNS)) {
            while (cursor.moveToNext()) {
                if (!name.equals(name(cursor))) continue;
                if (found != null) throw new Conflict("存在同名项目，无法区分");
                String id = cursor.getString(cursor.getColumnIndexOrThrow(Document.COLUMN_DOCUMENT_ID));
                Uri uri = DocumentsContract.buildDocumentUriUsingTree(root, id);
                if (uri.equals(root) || uri.equals(parent.uri)) throw new IOException("目录循环");
                found = new Node(uri, entry(cursor, false),
                        (int) number(cursor, Document.COLUMN_FLAGS, 0));
            }
        }
        return found;
    }

    private Node resolve(String path) throws IOException {
        if (path == null || !path.startsWith("/")) throw new ProtocolException("路径无效");
        Node node = document(root);
        if (single) {
            if (path.equals("/")) return new Node(root, new Entry(node.entry.name, true, 0, 0), 0);
            if (path.equals("/" + node.entry.name)) return node;
            throw new FileNotFoundException("未共享此文件");
        }
        if (!node.entry.dir) throw new IOException("请选择文件夹");
        if (path.equals("/")) return node;
        String[] parts = path.substring(1).split("/", -1);
        if (parts.length > 128) throw new ProtocolException("目录层级过深");
        for (String part : parts) {
            if (!visible(part)) throw new ProtocolException("路径无效");
            node = child(node, part);
            if (node == null) throw new FileNotFoundException("项目不存在");
        }
        return node;
    }

    @Override public Entry stat(String path) throws IOException {
        return checked(() -> resolve(path).entry);
    }

    @Override public List<Entry> list(String path) throws IOException {
        return checked(() -> {
            if (single && "/".equals(path)) return Collections.singletonList(document(root).entry);
            Node parent = resolve(path);
            List<Entry> result = new ArrayList<>();
            // One provider query per directory, including all metadata needed for the list.
            try (Cursor cursor = children(parent, COLUMNS)) {
                while (cursor.moveToNext()) {
                    Entry entry = entry(cursor, false);
                    if (visible(entry.name)) result.add(entry);
                }
            }
            return result;
        });
    }

    @Override public InputStream open(String path) throws IOException {
        return checked(() -> {
            Node file = resolve(path);
            if (file.entry.dir) throw new FileNotFoundException("需要文件");
            InputStream data = resolver.openInputStream(file.uri);
            if (data == null) throw new IOException("无法打开文件");
            return data;
        });
    }

    private Set<String> names(Node parent) throws IOException {
        Set<String> names = new TreeSet<>(String.CASE_INSENSITIVE_ORDER);
        try (Cursor cursor = children(parent, Document.COLUMN_DISPLAY_NAME)) {
            while (cursor.moveToNext()) {
                String name = name(cursor);
                if (name != null) names.add(name);
            }
        }
        return names;
    }

    private static String unique(Set<String> names, String name) {
        if (!names.contains(name)) return name;
        int dot = name.lastIndexOf('.');
        if (dot <= 0) dot = name.length();
        for (int i = 2; ; i++) {
            String next = name.substring(0, dot) + " (" + i + ")" + name.substring(dot);
            if (!names.contains(next)) return next;
        }
    }

    private Node create(Node parent, String mime, String name) throws IOException {
        if (!parent.entry.dir || (parent.flags & Document.FLAG_DIR_SUPPORTS_CREATE) == 0) {
            throw new IOException("所选目录不支持写入");
        }
        Uri created = DocumentsContract.createDocument(resolver, parent.uri, mime, name);
        if (created == null) throw new IOException("创建失败");
        return document(created);
    }

    private Node directory(Node parent, String name) throws IOException {
        Node dir = child(parent, name);
        if (dir == null) dir = create(parent, Document.MIME_TYPE_DIR, name);
        if (!dir.entry.dir || !name.equals(dir.entry.name)) throw new Conflict("无法创建同名目录");
        return dir;
    }

    // Serialize mutations so requests cannot rename a target or its parents during a write.
    @Override public synchronized String upload(String dir, String rel, String name, InputStream data)
            throws IOException {
        return checked(() -> {
            if (single) throw new ProtocolException("单文件仅允许下载");
            checkName(name);
            String[] parts = rel.isEmpty() ? new String[0] : rel.split("/", -1);
            if (parts.length > 32) throw new ProtocolException("目录层级过深");
            for (String part : parts) checkName(part);
            Node parent = resolve(dir);
            for (String part : parts) parent = directory(parent, part);

            String filename = unique(names(parent), name);
            int dot = filename.lastIndexOf('.');
            String mime = dot < 0 ? null : MimeTypeMap.getSingleton().getMimeTypeFromExtension(
                    filename.substring(dot + 1).toLowerCase(Locale.ROOT));
            Node file = create(parent, mime == null ? "application/octet-stream" : mime, filename);
            if (file.entry.dir || !visible(file.entry.name)) throw new IOException("文件名不可用");
            try (OutputStream out = resolver.openOutputStream(file.uri, "w")) {
                if (out == null) throw new IOException("写入失败");
                byte[] buffer = new byte[65536];
                int n;
                while ((n = data.read(buffer)) != -1) out.write(buffer, 0, n);
            } catch (IOException | RuntimeException failure) {
                // Only remove this newly created, incomplete upload. User deletes always move.
                try {
                    DocumentsContract.deleteDocument(resolver, file.uri);
                } catch (IOException | RuntimeException ignored) {
                    // The provider may already have removed it or revoked access.
                }
                throw failure;
            }
            return file.entry.name;
        });
    }

    private Node parentOf(String path) throws IOException {
        if (single || "/".equals(path)) throw new ProtocolException("不能修改共享根目录或单文件");
        int i = path.lastIndexOf('/');
        return resolve(i <= 0 ? "/" : path.substring(0, i));
    }

    @Override public synchronized void rename(String path, String name) throws IOException {
        checked(() -> {
            checkName(name);
            Node parent = parentOf(path);
            Node src = resolve(path);
            if (name.equals(src.entry.name)) return null;
            if (names(parent).contains(name)) throw new Conflict("已有同名文件或文件夹");
            if ((src.flags & Document.FLAG_SUPPORTS_RENAME) == 0 ||
                    DocumentsContract.renameDocument(resolver, src.uri, name) == null) {
                throw new IOException("无法重命名");
            }
            return null;
        });
    }

    @Override public synchronized void trash(String path) throws IOException {
        checked(() -> {
            Node parent = parentOf(path);
            Node src = resolve(path);
            if (Build.VERSION.SDK_INT < 24 || (src.flags & Document.FLAG_SUPPORTS_MOVE) == 0) {
                throw new IOException("移到回收站需要 Android 7.0 以上且存储服务支持移动");
            }
            // A separate folder avoids changing the original name before the move succeeds.
            Node bin = directory(document(root), Names.TRASH);
            String stamp = new SimpleDateFormat("yyyyMMdd-HHmmss-SSS", Locale.ROOT).format(new Date());
            Node target = create(bin, Document.MIME_TYPE_DIR, unique(names(bin), stamp));
            if (DocumentsContract.moveDocument(resolver, src.uri, parent.uri, target.uri) == null) {
                throw new IOException("无法移到回收站");
            }
            return null;
        });
    }
}
