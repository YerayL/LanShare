package io.github.yerayl.lanshare;

import static android.provider.DocumentsContract.Document;
import static java.nio.charset.StandardCharsets.UTF_8;
import static org.junit.Assert.*;

import android.Manifest;
import android.content.ContentResolver;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.ProviderInfo;
import android.database.Cursor;
import android.database.MatrixCursor;
import android.net.Uri;
import android.os.Build;
import android.os.CancellationSignal;
import android.os.Looper;
import android.os.ParcelFileDescriptor;
import android.provider.DocumentsContract;
import android.provider.DocumentsProvider;
import android.widget.EditText;
import android.widget.Switch;
import android.widget.TextView;

import org.junit.Before;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;
import org.junit.runner.RunWith;
import org.robolectric.Robolectric;
import org.robolectric.RobolectricTestRunner;
import org.robolectric.Shadows;
import org.robolectric.android.controller.ActivityController;
import org.robolectric.android.controller.ServiceController;
import org.robolectric.RuntimeEnvironment;
import org.robolectric.annotation.Config;
import org.robolectric.shadows.ShadowContentResolver;

import java.io.ByteArrayInputStream;
import java.io.File;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.io.InputStream;
import java.net.ProtocolException;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.file.Files;

@RunWith(RobolectricTestRunner.class)
@Config(sdk = {21, 35})
public class SafStorageTest {
    private static final String AUTHORITY = "io.github.yerayl.test.documents";
    @Rule public TemporaryFolder temp = new TemporaryFolder();
    private ContentResolver resolver;
    private SafStorage storage;
    private SharedPreferences prefs;

    @Before public void setup() throws IOException {
        ProviderInfo info = new ProviderInfo();
        info.authority = AUTHORITY;
        info.grantUriPermissions = info.exported = true;
        info.readPermission = info.writePermission = Manifest.permission.MANAGE_DOCUMENTS;
        DocumentsProvider provider = new LocalProvider();
        provider.attachInfo(RuntimeEnvironment.getApplication(), info);
        ShadowContentResolver.registerProviderInternal(AUTHORITY, provider);
        resolver = RuntimeEnvironment.getApplication().getContentResolver();
        prefs = LastShare.settings(RuntimeEnvironment.getApplication());
        prefs.edit().clear().apply();
        Uri tree = DocumentsContract.buildTreeDocumentUri(AUTHORITY, temp.getRoot().getPath());
        storage = new SafStorage(resolver, tree, false);
    }

    @Test public void foregroundServiceServesSelectedFileAndClosesPort() throws Exception {
        File file = temp.newFile("sample.txt");
        Files.write(file.toPath(), "sample-data".getBytes(UTF_8));
        Uri tree = DocumentsContract.buildTreeDocumentUri(AUTHORITY, temp.getRoot().getPath());
        Intent intent = new Intent().setData(tree).putExtra("key", "245681")
                .putExtra("name", "test").putExtra("readonly", true).putExtra("writable", true);
        ServiceController<ShareService> controller = Robolectric.buildService(ShareService.class).create();
        int port;
        try (ServerSocket busy = new ServerSocket(0)) {
            intent.putExtra("port", busy.getLocalPort());
            controller.get().onStartCommand(intent, 0, 1);
            for (int i = 0; i < 200 && ShareService.session.port == 0; i++) {
                Thread.sleep(10);
                Shadows.shadowOf(Looper.getMainLooper()).idle();
            }
            port = ShareService.session.port;
            assertTrue(port > 0);
            assertNotEquals(busy.getLocalPort(), port);
            assertEquals(port, LastShare.port(prefs));
            assertEquals(tree.toString(), prefs.getString("uri", null));
            assertFalse(prefs.contains("key"));
            assertFalse(prefs.contains("readonly"));
            try (Socket client = new Socket("127.0.0.1", port)) {
                client.setSoTimeout(5000);
                client.getOutputStream().write(("GET /f?p=/sample.txt&k=245681 HTTP/1.1\r\n"
                        + "Host: 127.0.0.1:" + port + "\r\nConnection: close\r\n\r\n").getBytes(UTF_8));
                String response = new String(client.getInputStream().readAllBytes(), UTF_8);
                assertTrue(response, response.startsWith("HTTP/1.1 200"));
                assertTrue(response.endsWith("\r\n\r\nsample-data"));
            }
        } finally {
            controller.destroy();
        }
        assertNull(ShareService.session);
        assertThrows(IOException.class, () -> new Socket("127.0.0.1", port).close());
        try (ActivityController<MainActivity> ui = Robolectric.buildActivity(MainActivity.class).setup()) {
            MainActivity activity = ui.get();
            awaitSelection(activity);
            assertEquals(temp.getRoot().getName(), text(activity, R.id.selection));
            assertEquals(Integer.toString(port), text(activity, R.id.port));
            assertTrue(activity.findViewById(R.id.readonly).isEnabled());
            assertTrue(((Switch) activity.findViewById(R.id.readonly)).isChecked());
            assertNull(ShareService.session);
        }
    }

    private static String text(MainActivity activity, int id) {
        return ((TextView) activity.findViewById(id)).getText().toString();
    }

    private static void awaitSelection(MainActivity activity) throws InterruptedException {
        for (int i = 0; i < 200 && !activity.findViewById(R.id.toggle).isEnabled(); i++) {
            Thread.sleep(10);
            Shadows.shadowOf(Looper.getMainLooper()).idle();
        }
        assertTrue(activity.findViewById(R.id.toggle).isEnabled());
    }

    @Test public void singleFileForcesReadOnlyAndUnstartedEditsAreNotRemembered() throws Exception {
        Uri uri = DocumentsContract.buildDocumentUri(AUTHORITY, temp.newFile("旅行.jpg").getPath());
        assertTrue(LastShare.remember(RuntimeEnvironment.getApplication(), uri, true, false, 29123));
        try (ActivityController<MainActivity> ui = Robolectric.buildActivity(MainActivity.class).setup()) {
            MainActivity activity = ui.get();
            awaitSelection(activity);
            assertEquals("旅行.jpg", text(activity, R.id.selection));
            assertFalse(activity.findViewById(R.id.readonly).isEnabled());
            EditText port = activity.findViewById(R.id.port);
            port.setText("70000");
            activity.findViewById(R.id.toggle).performClick();
            assertNotNull(port.getError());
            assertNull(Shadows.shadowOf(activity).getNextStartedService());
            port.setText("8123");
            activity.findViewById(R.id.toggle).performClick();
            Intent intent = Shadows.shadowOf(activity).getNextStartedService();
            assertTrue(intent.getBooleanExtra("readonly", false));
            assertEquals(8123, intent.getIntExtra("port", -1));
            assertEquals(uri, intent.getData());
            assertEquals(29123, LastShare.port(prefs));
        }
    }

    @Test public void changingSelectionKeepsPreviousGrantUntilSuccessfulStart() throws Exception {
        Uri tree = DocumentsContract.buildTreeDocumentUri(AUTHORITY, temp.getRoot().getPath());
        Uri file = DocumentsContract.buildDocumentUri(AUTHORITY, temp.newFile("another.txt").getPath());
        assertTrue(LastShare.remember(RuntimeEnvironment.getApplication(), tree, false, true, 23456));
        try (ActivityController<MainActivity> ui = Robolectric.buildActivity(MainActivity.class).setup()) {
            MainActivity activity = ui.get();
            awaitSelection(activity);
            activity.findViewById(R.id.file).performClick();
            Intent picker = Shadows.shadowOf(activity).getNextStartedActivity();
            Shadows.shadowOf(activity).receiveResult(picker, android.app.Activity.RESULT_OK,
                    new Intent().setData(file).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION));
            awaitSelection(activity);
            assertEquals("another.txt", text(activity, R.id.selection));
            assertEquals(tree.toString(), prefs.getString("uri", null));
            assertNotEquals(0, LastShare.grants(resolver, tree));
            assertEquals(0, LastShare.grants(resolver, file));
        }
        assertTrue(LastShare.remember(RuntimeEnvironment.getApplication(), file, true, false, 23457));
        assertEquals(0, LastShare.grants(resolver, tree));
        assertEquals(file.toString(), prefs.getString("uri", null));
        assertTrue(prefs.getBoolean("single", false));
    }

    @Test public void revokedGrantAndOldRequestedPortAreNotRestored() throws Exception {
        Uri uri = DocumentsContract.buildDocumentUri(AUTHORITY, temp.newFile("revoked.txt").getPath());
        prefs.edit().putString("uri", uri.toString()).putBoolean("single", true)
                .putString("port", "8000").putString("name", "revoked.txt").apply();
        try (ActivityController<MainActivity> ui = Robolectric.buildActivity(MainActivity.class).setup()) {
            MainActivity activity = ui.get();
            awaitSelection(activity);
            assertEquals(activity.getString(R.string.select), text(activity, R.id.selection));
            assertEquals("18000", text(activity, R.id.port));
            assertTrue(activity.findViewById(R.id.file).isEnabled());
            assertNull(ShareService.session);
        }
    }

    @Test public void missingFileDoesNotPreventRestoringSuccessfulPort() throws Exception {
        File file = temp.newFile("gone.txt");
        Uri uri = DocumentsContract.buildDocumentUri(AUTHORITY, file.getPath());
        assertTrue(LastShare.remember(RuntimeEnvironment.getApplication(), uri, true, false, 26341));
        assertTrue(file.delete());
        try (ActivityController<MainActivity> ui = Robolectric.buildActivity(MainActivity.class).setup()) {
            MainActivity activity = ui.get();
            awaitSelection(activity);
            assertEquals(activity.getString(R.string.select), text(activity, R.id.selection));
            assertEquals("26341", text(activity, R.id.port));
            assertTrue(activity.findViewById(R.id.folder).isEnabled());
            assertNull(ShareService.session);
        }
    }

    @Test public void serviceFailurePreservesLastSuccessfulSettings() throws Exception {
        Uri tree = DocumentsContract.buildTreeDocumentUri(AUTHORITY, temp.getRoot().getPath());
        assertTrue(LastShare.remember(RuntimeEnvironment.getApplication(), tree, false, true, 21000));
        Uri missing = DocumentsContract.buildDocumentUri(AUTHORITY, new File(temp.getRoot(), "gone").getPath());
        Intent intent = new Intent().setData(missing).putExtra("single", true)
                .putExtra("port", 25000).putExtra("name", "gone");
        ServiceController<ShareService> controller = Robolectric.buildService(ShareService.class).create();
        try {
            controller.get().onStartCommand(intent, 0, 1);
            for (int i = 0; i < 200 && ShareService.failure == null; i++) {
                Thread.sleep(10);
                Shadows.shadowOf(Looper.getMainLooper()).idle();
            }
            assertNotNull(ShareService.failure);
            assertEquals(21000, LastShare.port(prefs));
            assertEquals(tree.toString(), prefs.getString("uri", null));
            assertNotEquals(0, LastShare.grants(resolver, tree));
        } finally {
            controller.destroy();
            ShareService.failure = null;
        }
    }

    @Test public void singleFileIsAnIsolatedReadOnlyDirectory() throws Exception {
        File file = temp.newFile("照片.jpg");
        temp.newFile("other");
        Files.write(file.toPath(), new byte[] {42});
        Uri uri = DocumentsContract.buildDocumentUri(AUTHORITY, file.getPath());
        SafStorage single = new SafStorage(resolver, uri, true);
        assertTrue(single.stat("/").dir);
        assertEquals(1, single.list("/").size());
        assertEquals("照片.jpg", single.list("/").get(0).name);
        try (InputStream in = single.open("/照片.jpg")) {
            assertEquals(42, in.read());
        }
        assertThrows(FileNotFoundException.class, () -> single.open("/other"));
        assertThrows(IOException.class, () -> single.trash("/照片.jpg"));
        assertThrows(IOException.class, () -> single.rename("/照片.jpg", "new"));
        assertThrows(IOException.class, () -> single.upload("/", "", "new", null));
    }

    @Test public void nestedUploadNeverOverwritesAndInterruptedUploadIsRemoved() throws Exception {
        byte[] data = "内容".getBytes(UTF_8);
        assertEquals("a.txt", storage.upload("/", "资料/sub", "a.txt", new ByteArrayInputStream(data)));
        assertEquals("a (2).txt", storage.upload("/资料/sub", "", "a.txt",
                new ByteArrayInputStream(new byte[0])));
        assertEquals(2, storage.list("/资料/sub").size());
        assertThrows(Storage.Conflict.class, () -> storage.rename("/资料/sub/a.txt", "a (2).txt"));
        storage.rename("/资料/sub/a.txt", "b.txt");
        assertArrayEquals(data, Files.readAllBytes(new File(temp.getRoot(), "资料/sub/b.txt").toPath()));
        InputStream broken = new InputStream() {
            @Override public int read() throws IOException { throw new IOException("disconnect"); }
        };
        assertThrows(IOException.class, () -> storage.upload("/", "", "partial", broken));
        assertFalse(new File(temp.getRoot(), "partial").exists());
    }

    @Test public void traversalAndTrashAreInaccessible() throws Exception {
        temp.newFolder(Names.TRASH);
        assertTrue(storage.list("/").isEmpty());
        assertThrows(ProtocolException.class, () -> storage.list("/" + Names.TRASH));
        assertThrows(ProtocolException.class, () -> storage.open("/../outside"));
        assertThrows(ProtocolException.class, () -> storage.upload("/", "new/../bad", "a", null));
        assertFalse(new File(temp.getRoot(), "new").exists());
        assertThrows(ProtocolException.class, () -> storage.trash("/"));
    }

    @Test public void deleteOnlyMovesWhenSupported() throws Exception {
        File src = temp.newFile("keep");
        if (Build.VERSION.SDK_INT < 24) {
            assertThrows(IOException.class, () -> storage.trash("/keep"));
            assertTrue(src.exists());
        } else {
            storage.trash("/keep");
            assertFalse(src.exists());
            assertTrue(storage.list("/").isEmpty());
            File[] bins = new File(temp.getRoot(), Names.TRASH).listFiles();
            assertNotNull(bins);
            assertEquals(1, bins.length);
            assertTrue(new File(bins[0], "keep").isFile());
        }
    }

    /** Test-only document IDs are absolute paths in the JUnit temporary directory. */
    private static final class LocalProvider extends DocumentsProvider {
        @Override public boolean onCreate() { return true; }
        @Override public Cursor queryRoots(String[] columns) { throw new UnsupportedOperationException(); }

        @Override public boolean isChildDocument(String parent, String id) {
            return id.startsWith(parent + File.separator);
        }

        private void add(MatrixCursor cursor, File file) {
            MatrixCursor.RowBuilder row = cursor.newRow();
            for (String column : cursor.getColumnNames()) {
                switch (column) {
                    case Document.COLUMN_DOCUMENT_ID: row.add(file.getPath()); break;
                    case Document.COLUMN_DISPLAY_NAME: row.add(file.getName()); break;
                    case Document.COLUMN_SIZE: row.add(file.length()); break;
                    case Document.COLUMN_MIME_TYPE:
                        row.add(file.isDirectory() ? Document.MIME_TYPE_DIR : "text/plain"); break;
                    case Document.COLUMN_FLAGS:
                        row.add(Document.FLAG_SUPPORTS_MOVE | Document.FLAG_SUPPORTS_RENAME
                                | Document.FLAG_DIR_SUPPORTS_CREATE | Document.FLAG_SUPPORTS_DELETE); break;
                    default: row.add(null);
                }
            }
        }

        @Override public Cursor queryDocument(String id, String[] columns) {
            MatrixCursor cursor = new MatrixCursor(columns);
            if (new File(id).exists()) add(cursor, new File(id));
            return cursor;
        }

        @Override public Cursor queryChildDocuments(String parent, String[] columns, String sort) {
            MatrixCursor cursor = new MatrixCursor(columns);
            File[] files = new File(parent).listFiles();
            if (files != null) for (File file : files) add(cursor, file);
            return cursor;
        }

        @Override public ParcelFileDescriptor openDocument(String id, String mode, CancellationSignal s)
                throws FileNotFoundException {
            return ParcelFileDescriptor.open(new File(id), ParcelFileDescriptor.parseMode(mode));
        }

        @Override public String createDocument(String parent, String mime, String name) {
            File file = new File(parent, name);
            try {
                assertTrue(Document.MIME_TYPE_DIR.equals(mime) ? file.mkdir() : file.createNewFile());
            } catch (IOException e) {
                throw new AssertionError(e);
            }
            return file.getPath();
        }

        @Override public String moveDocument(String id, String parent, String target) {
            File dst = new File(target, new File(id).getName());
            assertTrue(new File(id).renameTo(dst));
            return dst.getPath();
        }

        @Override public String renameDocument(String id, String name) {
            File dst = new File(new File(id).getParent(), name);
            assertTrue(new File(id).renameTo(dst));
            return dst.getPath();
        }

        @Override public void deleteDocument(String id) {
            assertEquals("partial", new File(id).getName());
            assertTrue(new File(id).delete());
        }
    }
}
