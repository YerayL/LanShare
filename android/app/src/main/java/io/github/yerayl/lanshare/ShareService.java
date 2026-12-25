package io.github.yerayl.lanshare;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Intent;
import android.content.SharedPreferences;
import android.net.Uri;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.widget.Toast;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.net.BindException;
import java.net.Inet4Address;
import java.net.InetAddress;
import java.net.NetworkInterface;
import java.net.SocketException;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Enumeration;
import java.util.List;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;

/** A share exists only until the user stops it or the process is killed. */
public final class ShareService extends Service {
    private static final int NOTIFICATION = 1;
    private static final String CHANNEL = "sharing";
    private static final String STOP = "io.github.yerayl.lanshare.STOP";

    // All UI state is published on the main thread. Never store the key on disk.
    static final class Session {
        final String name, key;
        final boolean readOnly;
        final int port;
        final List<LanAddress> addresses;

        Session(String name, String key, boolean readOnly, int port, List<LanAddress> addresses) {
            this.name = name;
            this.key = key;
            this.readOnly = readOnly;
            this.port = port;
            this.addresses = addresses;
        }

        String link(int index) {
            return "http://" + addresses.get(index).ip + ":" + port + "/" +
                    (key.isEmpty() ? "" : "?k=" + Uri.encode(key));
        }

        String notificationText(SharedPreferences settings) {
            int index = LanAddress.preferred(settings, addresses);
            return index < 0 ? "等待连接局域网" :
                    addresses.get(index).ip + ":" + port + (readOnly ? " · 只读" : " · 可读写");
        }
    }

    static Session session;
    static String failure;
    static Runnable observer;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final ScheduledExecutorService worker = Executors.newSingleThreadScheduledExecutor();
    private volatile boolean destroyed;
    private volatile ShareServer server;
    private final SharedPreferences.OnSharedPreferenceChangeListener networkChanged = (settings, key) -> {
        if (LanAddress.PREFERENCE.equals(key) && !destroyed && session != null && session.port > 0) {
            startForeground(NOTIFICATION, notification(session.notificationText(settings)));
        }
    };

    @Override public void onCreate() {
        super.onCreate();
        LastShare.settings(this).registerOnSharedPreferenceChangeListener(networkChanged);
    }

    private static void changed() {
        if (observer != null) observer.run();
    }

    @Override public IBinder onBind(Intent intent) {
        return null;
    }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent == null || STOP.equals(intent.getAction())) {
            stopSelf();
            return START_NOT_STICKY;
        }
        if (session != null) return START_NOT_STICKY;
        boolean single = intent.getBooleanExtra("single", false);
        boolean readOnly = single || intent.getBooleanExtra("readonly", true);
        String key = intent.getStringExtra("key");
        Session pending = new Session(intent.getStringExtra("name"), key == null ? "" : key,
                readOnly, 0, Collections.emptyList());
        failure = null;
        session = pending;
        try {
            startForeground(NOTIFICATION, notification("正在启动共享…"));
            changed();
            worker.execute(() -> start(intent.getData(), single, intent.getBooleanExtra("writable", false),
                    pending, intent.getIntExtra("port", ShareServer.DEFAULT_PORT)));
        } catch (RuntimeException e) {
            failure = "无法启动前台服务，请检查系统权限";
            stopSelf();
        }
        return START_NOT_STICKY;
    }

    private void start(Uri uri, boolean single, boolean writable, Session pending, int requestedPort) {
        try {
            SafStorage storage = new SafStorage(getContentResolver(), uri, single);
            ShareServer http = new ShareServer(storage, webPage(), pending.key, pending.readOnly);
            http.canTrash = http.zip64 = Build.VERSION.SDK_INT >= 24;
            server = http;
            if (destroyed) {
                http.close();
                return;
            }
            int port = http.start(requestedPort);
            if (destroyed) return;
            if (!LastShare.remember(this, uri, single, writable, port)) {
                main.post(() -> {
                    if (!destroyed) Toast.makeText(this, "此位置只允许临时访问，下次需重新选择",
                            Toast.LENGTH_LONG).show();
                });
            }
            worker.scheduleWithFixedDelay(() -> {
                List<LanAddress> addresses = addresses();
                main.post(() -> {
                    if (destroyed || session == null ||
                            (session.port == port && addresses.equals(session.addresses))) return;
                    session = new Session(pending.name, pending.key, pending.readOnly, port, addresses);
                    startForeground(NOTIFICATION, notification(session.notificationText(LastShare.settings(this))));
                    changed();
                });
            }, 0, 5, TimeUnit.SECONDS);
        } catch (Exception e) {
            main.post(() -> {
                if (destroyed) return;
                failure = e instanceof BindException ? "无法获取可用端口，请检查网络后重试" :
                        "共享启动失败，请检查网络并重新选择文件或文件夹";
                stopSelf();
            });
        }
    }

    private byte[] webPage() throws IOException {
        try (InputStream in = getAssets().open("index.html")) {
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            byte[] buffer = new byte[8192];
            int n;
            while ((n = in.read(buffer)) != -1) out.write(buffer, 0, n);
            return out.toByteArray();
        }
    }

    static List<LanAddress> addresses() {
        List<LanAddress> result = new ArrayList<>();
        try {
            Enumeration<NetworkInterface> all = NetworkInterface.getNetworkInterfaces();
            while (all != null && all.hasMoreElements()) {
                NetworkInterface network = all.nextElement();
                String name = network.getName();
                if (name == null || LanAddress.isHyperV(name) || LanAddress.isHyperV(network.getDisplayName())
                        || network.isLoopback() || !network.isUp()) continue;
                for (InetAddress address : Collections.list(network.getInetAddresses())) {
                    if (address instanceof Inet4Address && address.isSiteLocalAddress()) {
                        LanAddress entry = new LanAddress(name, address.getHostAddress());
                        if (name.startsWith("wlan")) result.add(0, entry);
                        else result.add(entry);
                    }
                }
            }
        } catch (SocketException | RuntimeException ignored) {
            // Network interfaces may disappear while enumerating them. Retry next tick.
        }
        return result;
    }

    private Notification notification(String text) {
        Notification.Builder builder;
        if (Build.VERSION.SDK_INT >= 26) {
            NotificationManager manager = getSystemService(NotificationManager.class);
            manager.createNotificationChannel(new NotificationChannel(CHANNEL, "局域网共享",
                    NotificationManager.IMPORTANCE_LOW));
            builder = new Notification.Builder(this, CHANNEL);
        } else {
            builder = new Notification.Builder(this);
        }
        int flags = PendingIntent.FLAG_UPDATE_CURRENT;
        if (Build.VERSION.SDK_INT >= 23) flags |= PendingIntent.FLAG_IMMUTABLE;
        PendingIntent open = PendingIntent.getActivity(this, 0,
                new Intent(this, MainActivity.class), flags);
        PendingIntent end = PendingIntent.getService(this, 1,
                new Intent(this, ShareService.class).setAction(STOP), flags);
        return builder.setSmallIcon(R.drawable.notification)
                .setContentTitle("LanShare · 局域网共享")
                .setContentText(text).setContentIntent(open)
                .setOngoing(true).setOnlyAlertOnce(true)
                .addAction(android.R.drawable.ic_menu_close_clear_cancel, "停止共享", end)
                .build();
    }

    @Override public void onDestroy() {
        destroyed = true;
        LastShare.settings(this).unregisterOnSharedPreferenceChangeListener(networkChanged);
        worker.shutdownNow();
        ShareServer current = server;
        if (current != null) current.close();
        session = null;
        stopForeground(true);
        changed();
        super.onDestroy();
    }
}
