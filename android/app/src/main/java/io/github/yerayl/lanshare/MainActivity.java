package io.github.yerayl.lanshare;

import android.Manifest;
import android.app.Activity;
import android.app.AlertDialog;
import android.content.ActivityNotFoundException;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.graphics.Bitmap;
import android.graphics.Color;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.view.View;
import android.view.inputmethod.InputMethodManager;
import android.widget.Button;
import android.widget.EditText;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.Switch;
import android.widget.TextView;
import android.widget.Toast;

import com.google.zxing.BarcodeFormat;
import com.google.zxing.WriterException;
import com.google.zxing.common.BitMatrix;
import com.google.zxing.qrcode.QRCodeWriter;

import java.security.SecureRandom;
import java.util.Locale;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

public final class MainActivity extends Activity {
    private static final int FOLDER = 1, FILE = 2, NOTIFICATIONS = 3;
    private static final int READ = Intent.FLAG_GRANT_READ_URI_PERMISSION;
    private static final int WRITE = Intent.FLAG_GRANT_WRITE_URI_PERMISSION;
    private static final SecureRandom RANDOM = new SecureRandom();

    private final ExecutorService worker = Executors.newSingleThreadExecutor();
    private final Runnable render = this::render;
    private SharedPreferences settings;
    private Uri uri;
    private boolean single, writable, selecting;
    private String name;
    private int selectedLink;
    private EditText port, key;
    private Switch readOnly;
    private Button toggle;
    private TextView access;
    private ShareService.Session displayed;

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        setContentView(R.layout.main);
        if (Build.VERSION.SDK_INT >= 35) {
            getWindow().getDecorView().setSystemUiVisibility(View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR);
        }
        settings = LastShare.settings(this);
        port = findViewById(R.id.port);
        port.setSaveEnabled(false);
        port.setText(Integer.toString(LastShare.port(settings)));
        key = findViewById(R.id.key);
        key.setSaveEnabled(false);
        randomKey();
        access = findViewById(R.id.access);
        readOnly = findViewById(R.id.readonly);
        readOnly.setSaveEnabled(false);
        readOnly.setOnCheckedChangeListener((button, checked) -> describeAccess());
        toggle = findViewById(R.id.toggle);
        toggle.setOnClickListener(v -> {
            if (ShareService.session != null) stopService(new Intent(this, ShareService.class));
            else prepare();
        });
        findViewById(R.id.refresh).setOnClickListener(v -> randomKey());
        findViewById(R.id.folder).setOnClickListener(v -> choose(false));
        findViewById(R.id.file).setOnClickListener(v -> choose(true));
        findViewById(R.id.copy).setOnClickListener(v -> {
            if (displayed == null || selectedLink < 0) return;
            ClipboardManager clipboard = (ClipboardManager) getSystemService(CLIPBOARD_SERVICE);
            clipboard.setPrimaryClip(ClipData.newPlainText("LanShare", displayed.link(selectedLink)));
            if (Build.VERSION.SDK_INT < 33) toast("已复制共享链接");
        });
        findViewById(R.id.send).setOnClickListener(v -> {
            if (displayed == null || selectedLink < 0) return;
            Intent send = new Intent(Intent.ACTION_SEND).setType("text/plain")
                    .putExtra(Intent.EXTRA_TEXT, displayed.link(selectedLink));
            startActivity(Intent.createChooser(send, "发送共享链接"));
        });
        if (ShareService.session == null) restoreSelection();
    }

    private void randomKey() {
        key.setText(String.format(Locale.US, "%06d", RANDOM.nextInt(1000000)));
    }

    @Override protected void onStart() {
        super.onStart();
        ShareService.observer = render;
        render();
    }

    @Override protected void onStop() {
        if (ShareService.observer == render) ShareService.observer = null;
        super.onStop();
    }

    @Override protected void onDestroy() {
        worker.shutdownNow();
        super.onDestroy();
    }

    private void choose(boolean file) {
        Intent intent = new Intent(file ? Intent.ACTION_OPEN_DOCUMENT : Intent.ACTION_OPEN_DOCUMENT_TREE);
        intent.addFlags(READ | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
        if (file) intent.setType("*/*").addCategory(Intent.CATEGORY_OPENABLE);
        else intent.addFlags(WRITE | Intent.FLAG_GRANT_PREFIX_URI_PERMISSION);
        try {
            startActivityForResult(intent, file ? FILE : FOLDER);
        } catch (ActivityNotFoundException e) {
            toast("系统文件选择器不可用，请启用系统的文件管理应用");
        }
    }

    @Override protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        if ((request != FILE && request != FOLDER) || result != RESULT_OK ||
                data == null || data.getData() == null) return;
        boolean file = request == FILE;
        readSelection(data.getData(), file, data.getFlags() & (file ? READ : READ | WRITE), false);
    }

    private void restoreSelection() {
        String saved = settings.getString("uri", null);
        if (saved != null) readSelection(Uri.parse(saved), settings.getBoolean("single", false), 0, true);
    }

    private void readSelection(Uri chosen, boolean file, int flags, boolean restoring) {
        selecting = true;
        render();
        worker.execute(() -> {
            try {
                int granted = restoring ? LastShare.grants(getContentResolver(), chosen) : flags;
                if (restoring && (granted & READ) == 0) throw new SecurityException();
                String label = new SafStorage(getContentResolver(), chosen, file).stat("/").name;
                runOnUiThread(() -> select(chosen, file, granted, label));
            } catch (Exception e) {
                runOnUiThread(() -> {
                    if (isDestroyed()) return;
                    selecting = false;
                    render();
                    toast(restoring ? "上次共享的位置已失效或无权访问，请重新选择" : "无法访问此位置，请重新选择");
                });
            }
        });
    }

    private void select(Uri chosen, boolean file, int flags, String label) {
        if (isDestroyed()) return;
        selecting = false;
        uri = chosen;
        name = label;
        single = file;
        writable = !file && (flags & WRITE) != 0;
        readOnly.setChecked(true);
        render();
    }

    private void describeAccess() {
        if (readOnly.isChecked()) {
            access.setText("仅允许浏览、下载和打包");
        } else {
            access.setText(Build.VERSION.SDK_INT >= 24 ? "允许上传、重命名和移入回收站" :
                    "允许上传和重命名，当前系统不支持移入回收站");
        }
    }

    private void render() {
        ShareService.Session session = ShareService.session;
        boolean active = session != null;
        findViewById(R.id.config).setVisibility(active ? View.GONE : View.VISIBLE);
        findViewById(R.id.live).setVisibility(active ? View.VISIBLE : View.GONE);
        toggle.setText(active ? R.string.stop : R.string.start);
        toggle.setEnabled(active || !selecting);
        toggle.setAlpha(!active && selecting ? 0.5f : 1f);
        toggle.setBackgroundTintList(android.content.res.ColorStateList.valueOf(
                active ? 0xffad3f36 : 0xff00796b));
        TextView status = findViewById(R.id.status);
        status.setText(!active ? "未共享" : session.port == 0 ? "启动中" :
                session.addresses.isEmpty() ? "等待网络" : "共享中");
        if (active) {
            if (session != displayed) {
                displayed = session;
                if (session.port > 0) port.setText(Integer.toString(session.port));
                showLinks(session, LanAddress.preferred(settings, session.addresses));
            }
            return;
        }
        if (displayed != null) {
            randomKey();
            readOnly.setChecked(true);
            if (ShareService.failure == null) port.setText(Integer.toString(LastShare.port(settings)));
            displayed = null;
            // The activity may have been recreated while the service was running.
            if (uri == null && !selecting) restoreSelection();
        }
        findViewById(R.id.folder).setEnabled(!selecting);
        findViewById(R.id.file).setEnabled(!selecting);
        TextView selection = findViewById(R.id.selection);
        selection.setText(selecting ? "正在读取…" : uri == null ? getString(R.string.select) : name);
        TextView note = findViewById(R.id.selectionNote);
        note.setText(uri == null ? getString(R.string.select_note) : single ? "单个文件 · 只读" :
                writable ? "文件夹 · 包含子目录" : "文件夹 · 仅获读取权限");
        readOnly.setEnabled(uri == null || writable);
        if (uri != null && !writable) readOnly.setChecked(true);
        describeAccess();
        if (ShareService.failure != null) {
            toast(ShareService.failure);
            ShareService.failure = null;
        }
    }

    private void prepare() {
        if (uri == null) {
            choose(false);
            return;
        }
        String value = port.getText().toString();
        int number;
        try {
            number = value.isEmpty() ? ShareServer.DEFAULT_PORT : Integer.parseInt(value);
        } catch (NumberFormatException e) {
            number = 0;
        }
        if (number < 1024 || number > 65535) {
            port.setError("请输入 1024 至 65535 的端口");
            return;
        }
        final int requestedPort = number;
        String secret = key.getText().toString().trim();
        boolean ro = readOnly.isChecked() || !writable;
        if (secret.isEmpty()) {
            new AlertDialog.Builder(this).setTitle("不设置访问口令？")
                    .setMessage(ro ? "局域网内的其他设备都能浏览和下载共享内容。" :
                            "局域网内的其他设备都能读写共享内容，包括重命名和移入回收站。")
                    .setNegativeButton("取消", null)
                    .setPositiveButton("继续共享", (d, which) -> start(requestedPort, secret, ro)).show();
        } else {
            start(requestedPort, secret, ro);
        }
    }

    private void start(int number, String secret, boolean ro) {
        ((InputMethodManager) getSystemService(INPUT_METHOD_SERVICE))
                .hideSoftInputFromWindow(toggle.getWindowToken(), 0);
        Intent intent = new Intent(this, ShareService.class).setData(uri)
                .putExtra("single", single).putExtra("name", name).putExtra("port", number)
                .putExtra("writable", writable)
                .putExtra("key", secret).putExtra("readonly", ro);
        try {
            if (Build.VERSION.SDK_INT >= 26) startForegroundService(intent);
            else startService(intent);
        } catch (RuntimeException e) {
            toast("无法启动服务，请检查系统权限");
            return;
        }
        if (Build.VERSION.SDK_INT >= 33 && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                != PackageManager.PERMISSION_GRANTED && !settings.getBoolean("asked", false)) {
            settings.edit().putBoolean("asked", true).apply();
            requestPermissions(new String[]{Manifest.permission.POST_NOTIFICATIONS}, NOTIFICATIONS);
        }
    }

    private void showLinks(ShareService.Session session, int index) {
        selectedLink = index;
        TextView title = findViewById(R.id.title);
        title.setText(session.name);
        TextView mode = findViewById(R.id.accessLive);
        mode.setText(getString(R.string.mode_summary, session.readOnly ? "只读" : "可读写",
                session.key.isEmpty() ? "无口令" : getString(R.string.key_display, session.key)));
        boolean ready = !session.addresses.isEmpty();
        ImageView image = findViewById(R.id.qr);
        image.setImageDrawable(null);
        image.setVisibility(ready ? View.VISIBLE : View.GONE);
        findViewById(R.id.sendRow).setVisibility(ready ? View.VISIBLE : View.GONE);
        TextView help = findViewById(R.id.instructions);
        help.setText(session.port == 0 ? "正在启动服务…" : !ready ? "请连接 Wi-Fi 或开启热点，地址会自动刷新" :
                "用另一台设备扫码，或在浏览器输入下方地址" +
                        (session.addresses.size() > 1 ? "\n点选地址可切换二维码" : ""));
        LinearLayout links = findViewById(R.id.links);
        links.removeAllViews();
        if (!ready) return;
        for (int i = 0; i < session.addresses.size(); i++) {
            final int choice = i;
            Button link = new Button(this, null, 0, R.style.Secondary);
            link.setAllCaps(false);
            link.setGravity(android.view.Gravity.CENTER);
            link.setText(getString(R.string.address, session.addresses.get(i).ip, Integer.toString(session.port)));
            link.setBackgroundResource(i == index ? R.drawable.soft : R.drawable.field);
            link.setOnClickListener(v -> {
                if (session != ShareService.session) return;
                session.addresses.get(choice).remember(settings);
                showLinks(session, choice);
            });
            LinearLayout.LayoutParams params = new LinearLayout.LayoutParams(-1, -2);
            if (i > 0) params.topMargin = Math.round(6 * getResources().getDisplayMetrics().density);
            links.addView(link, params);
        }
        worker.execute(() -> {
            try {
                Bitmap code = qr(session.link(index));
                runOnUiThread(() -> {
                    if (session == displayed && selectedLink == index) image.setImageBitmap(code);
                });
            } catch (WriterException | IllegalArgumentException ignored) {
                runOnUiThread(() -> {
                    if (session == displayed && selectedLink == index) image.setVisibility(View.GONE);
                });
            }
        });
    }

    static Bitmap qr(String link) throws WriterException {
        BitMatrix bits = new QRCodeWriter().encode(link, BarcodeFormat.QR_CODE, 512, 512);
        int width = bits.getWidth();
        int[] pixels = new int[width * width];
        for (int i = 0; i < pixels.length; i++) {
            pixels[i] = bits.get(i % width, i / width) ? Color.BLACK : Color.WHITE;
        }
        return Bitmap.createBitmap(pixels, width, width, Bitmap.Config.ARGB_8888);
    }

    private void toast(String message) {
        Toast.makeText(this, message, Toast.LENGTH_LONG).show();
    }
}
