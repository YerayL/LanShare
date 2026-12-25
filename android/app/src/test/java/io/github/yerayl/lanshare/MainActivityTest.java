package io.github.yerayl.lanshare;

import static org.junit.Assert.*;
import static org.robolectric.Shadows.shadowOf;

import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.graphics.Bitmap;
import android.view.View;
import android.widget.EditText;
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
import org.robolectric.android.controller.ActivityController;
import org.robolectric.annotation.Config;

import java.util.Arrays;

@RunWith(RobolectricTestRunner.class)
@Config(sdk = {21, 35})
public class MainActivityTest {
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

    @Test public void linkSwitchingAndQrRoundTrip() throws Exception {
        ShareService.Session session = new ShareService.Session("资料", "a+&中", true, 8001,
                Arrays.asList("192.168.2.7", "10.0.0.8"));
        ShareService.session = session;
        try (ActivityController<MainActivity> ui = Robolectric.buildActivity(MainActivity.class).setup()) {
            Activity activity = ui.get();
            assertEquals(View.VISIBLE, activity.findViewById(R.id.live).getVisibility());
            assertEquals(View.GONE, activity.findViewById(R.id.config).getVisibility());
            assertEquals("资料", ((TextView) activity.findViewById(R.id.title)).getText().toString());
            assertEquals("8001", ((EditText) activity.findViewById(R.id.port)).getText().toString());
            android.widget.LinearLayout links = activity.findViewById(R.id.links);
            assertEquals(2, links.getChildCount());
            links.getChildAt(1).performClick();
            activity.findViewById(R.id.copy).performClick();
            android.content.ClipboardManager clip = (android.content.ClipboardManager)
                    activity.getSystemService(Context.CLIPBOARD_SERVICE);
            assertEquals(session.link(1), clip.getPrimaryClip().getItemAt(0).getText().toString());
            ShareService.session = null;
            ShareService.observer.run();
            assertEquals(View.GONE, activity.findViewById(R.id.live).getVisibility());
        }
        assertEquals("http://192.168.2.7:8001/?k=a%2B%26%E4%B8%AD", session.link(0));
        Bitmap bitmap = MainActivity.qr(session.link(0));
        int[] pixels = new int[512 * 512];
        bitmap.getPixels(pixels, 0, 512, 0, 0, 512, 512);
        BinaryBitmap image = new BinaryBitmap(new HybridBinarizer(new RGBLuminanceSource(512, 512, pixels)));
        assertEquals(session.link(0), new QRCodeReader().decode(image).getText());
    }
}
