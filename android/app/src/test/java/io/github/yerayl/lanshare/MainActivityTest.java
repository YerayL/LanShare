package io.github.yerayl.lanshare;

import static org.junit.Assert.*;
import static org.robolectric.Shadows.shadowOf;

import android.app.Activity;
import android.app.Notification;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.graphics.Bitmap;
import android.graphics.drawable.BitmapDrawable;
import android.os.Looper;
import android.view.View;
import android.widget.EditText;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.Switch;
import android.widget.TextView;

import com.google.zxing.BinaryBitmap;
import com.google.zxing.RGBLuminanceSource;
import com.google.zxing.common.HybridBinarizer;
import com.google.zxing.qrcode.QRCodeReader;

import org.junit.After;
import org.junit.Test;
import org.junit.runner.RunWith;
import org.robolectric.Robolectric;
import org.robolectric.RobolectricTestRunner;
import org.robolectric.RuntimeEnvironment;
import org.robolectric.android.controller.ActivityController;
import org.robolectric.android.controller.ServiceController;
import org.robolectric.annotation.Config;

import java.util.Arrays;
import java.util.Collections;

@RunWith(RobolectricTestRunner.class)
@Config(sdk = {21, 35})
public class MainActivityTest {
    private static final LanAddress WIFI = new LanAddress("wlan0", "192.168.2.7");
    private static final LanAddress CABLE = new LanAddress("eth0", "10.0.0.8");

    @After public void reset() {
        ShareService.session = null;
        ShareService.observer = null;
    }

    @Test public void defaultReadOnlyAndSystemPickers() {
        try (ActivityController<MainActivity> ui = Robolectric.buildActivity(MainActivity.class).setup()) {
            Activity activity = ui.get();
            assertTrue(((Switch) activity.findViewById(R.id.readonly)).isChecked());
            assertEquals("18000", ((EditText) activity.findViewById(R.id.port)).getText().toString());
            assertTrue(((EditText) activity.findViewById(R.id.key)).getText().toString().matches("[0-9]{6}"));
            activity.findViewById(R.id.folder).performClick();
            assertEquals(Intent.ACTION_OPEN_DOCUMENT_TREE, shadowOf(activity).getNextStartedActivity().getAction());
            activity.findViewById(R.id.file).performClick();
            Intent picker = shadowOf(activity).getNextStartedActivity();
            assertEquals(Intent.ACTION_OPEN_DOCUMENT, picker.getAction());
            assertTrue(picker.hasCategory(Intent.CATEGORY_OPENABLE));
        }
    }

    @Test public void networkChoiceUsesInterfaceAndAddressButNotTheirOrder() {
        SharedPreferences prefs = LastShare.settings(RuntimeEnvironment.getApplication());
        CABLE.remember(prefs);
        LanAddress changed = new LanAddress("eth0", "10.0.0.77");
        LanAddress renamed = new LanAddress("eth1", CABLE.ip);
        assertEquals(2, LanAddress.preferred(prefs, Arrays.asList(WIFI, changed, CABLE)));
        assertEquals(0, LanAddress.preferred(prefs, Arrays.asList(CABLE, WIFI)));
        assertEquals(1, LanAddress.preferred(prefs, Arrays.asList(renamed, changed)));
        assertEquals(1, LanAddress.preferred(prefs, Arrays.asList(WIFI, renamed)));
        assertEquals(-1, LanAddress.preferred(prefs, Collections.emptyList()));
        assertEquals(0, LanAddress.preferred(prefs, Collections.singletonList(WIFI)));
        assertEquals(1, LanAddress.preferred(prefs, Arrays.asList(WIFI, CABLE)));
        assertTrue(LanAddress.isHyperV("vEthernet (Default Switch)"));
        assertTrue(LanAddress.isHyperV("Microsoft Hyper-V Virtual Ethernet Adapter #3"));
        assertFalse(LanAddress.isHyperV("wlan0"));
        assertFalse(LanAddress.isHyperV("Ethernet"));
        assertFalse(LanAddress.isHyperV(null));
    }

    @Test public void linkSwitchingAndQrRoundTrip() throws Exception {
        ShareService.Session session = new ShareService.Session("资料", "a+&中", true, 8001,
                Arrays.asList(WIFI, CABLE));
        ShareService.session = session;
        ServiceController<ShareService> service = Robolectric.buildService(ShareService.class).create();
        try (ActivityController<MainActivity> ui = Robolectric.buildActivity(MainActivity.class).setup()) {
            Activity activity = ui.get();
            assertEquals(View.VISIBLE, activity.findViewById(R.id.live).getVisibility());
            assertEquals(View.GONE, activity.findViewById(R.id.config).getVisibility());
            assertEquals("资料", ((TextView) activity.findViewById(R.id.title)).getText().toString());
            assertEquals("8001", ((EditText) activity.findViewById(R.id.port)).getText().toString());
            LinearLayout links = activity.findViewById(R.id.links);
            assertEquals(2, links.getChildCount());
            links.getChildAt(1).performClick();
            assertEquals(session.link(1), copiedLink(activity));
            assertEquals(session.link(1), qrLink(activity));
            Notification notification = shadowOf(service.get()).getLastForegroundNotification();
            assertEquals("10.0.0.8:8001 · 只读", notification.extras.getString(Notification.EXTRA_TEXT));
            activity.findViewById(R.id.send).performClick();
            Intent chooser = shadowOf(activity).getNextStartedActivity();
            Intent send = chooser.getParcelableExtra(Intent.EXTRA_INTENT);
            assertEquals(session.link(1), send.getStringExtra(Intent.EXTRA_TEXT));
            ShareService.session = null;
            ShareService.observer.run();
            assertEquals(View.GONE, activity.findViewById(R.id.live).getVisibility());
        } finally {
            service.destroy();
        }
        assertEquals("http://192.168.2.7:8001/?k=a%2B%26%E4%B8%AD", session.link(0));
    }

    @Test public void reopenAndRefreshUseLivePortKeyAndPreferredNetwork() throws Exception {
        ShareService.session = new ShareService.Session("A", "old-key", true, 18000, Arrays.asList(WIFI, CABLE));
        try (ActivityController<MainActivity> first = Robolectric.buildActivity(MainActivity.class).setup()) {
            MainActivity activity = first.get();
            ((LinearLayout) activity.findViewById(R.id.links)).getChildAt(1).performClick();
            assertFalse(LastShare.settings(activity).getAll().toString().contains("old-key"));
        }
        ShareService.session = new ShareService.Session("B", "fresh", true, 24444, Arrays.asList(WIFI, CABLE));
        try (ActivityController<MainActivity> next = Robolectric.buildActivity(MainActivity.class).setup()) {
            MainActivity activity = next.get();
            assertEquals("http://10.0.0.8:24444/?k=fresh", copiedLink(activity));
            assertEquals(copiedLink(activity), qrLink(activity));
            ShareService.session = new ShareService.Session("B", "fresh", true, 24444, Collections.emptyList());
            ShareService.observer.run();
            assertEquals(View.GONE, activity.findViewById(R.id.sendRow).getVisibility());
            assertNull(((ImageView) activity.findViewById(R.id.qr)).getDrawable());
            ShareService.session = new ShareService.Session("B", "fresh", true, 24444, Collections.singletonList(WIFI));
            ShareService.observer.run();
            assertEquals("http://192.168.2.7:24444/?k=fresh", copiedLink(activity));
            LanAddress changed = new LanAddress("eth0", "10.0.0.77");
            ShareService.session = new ShareService.Session("B", "fresh", true, 24444, Arrays.asList(WIFI, changed));
            ShareService.observer.run();
            assertEquals("http://10.0.0.77:24444/?k=fresh", copiedLink(activity));
            assertEquals(copiedLink(activity), qrLink(activity));
            ((LinearLayout) activity.findViewById(R.id.links)).getChildAt(0).performClick();
            ShareService.session = new ShareService.Session("B", "fresh", true, 24444, Arrays.asList(changed, WIFI));
            ShareService.observer.run();
            assertEquals("http://192.168.2.7:24444/?k=fresh", copiedLink(activity));
        }
    }

    private static String copiedLink(Activity activity) {
        activity.findViewById(R.id.copy).performClick();
        android.content.ClipboardManager clip = (android.content.ClipboardManager)
                activity.getSystemService(Context.CLIPBOARD_SERVICE);
        return clip.getPrimaryClip().getItemAt(0).getText().toString();
    }

    private static String qrLink(Activity activity) throws Exception {
        ImageView image = activity.findViewById(R.id.qr);
        for (int i = 0; i < 200 && image.getDrawable() == null; i++) {
            Thread.sleep(10);
            shadowOf(Looper.getMainLooper()).idle();
        }
        assertNotNull(image.getDrawable());
        Bitmap bitmap = ((BitmapDrawable) image.getDrawable()).getBitmap();
        int[] pixels = new int[512 * 512];
        bitmap.getPixels(pixels, 0, 512, 0, 0, 512, 512);
        BinaryBitmap code = new BinaryBitmap(new HybridBinarizer(new RGBLuminanceSource(512, 512, pixels)));
        return new QRCodeReader().decode(code).getText();
    }
}
