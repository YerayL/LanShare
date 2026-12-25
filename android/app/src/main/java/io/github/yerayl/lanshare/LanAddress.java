package io.github.yerayl.lanshare;

import android.content.SharedPreferences;

import java.util.List;
import java.util.Locale;

/** A live IPv4 address and its interface, independent of a share's port and access key. */
final class LanAddress {
    static final String PREFERENCE = "qrNetwork";
    private final String network;
    final String ip;

    LanAddress(String network, String ip) {
        this.network = network;
        this.ip = ip;
    }

    static boolean isHyperV(String name) {
        if (name == null) return false;
        String lower = name.toLowerCase(Locale.ROOT).replace("-", "").replace(" ", "");
        return lower.startsWith("vethernet") || lower.contains("hyperv");
    }

    void remember(SharedPreferences settings) {
        // Linux interface names cannot contain a slash.
        settings.edit().putString(PREFERENCE, network + "/" + ip).apply();
    }

    static int preferred(SharedPreferences settings, List<LanAddress> live) {
        if (live.isEmpty()) return -1;
        String saved = settings.getString(PREFERENCE, "");
        int split = saved.indexOf('/');
        if (split < 1 || split == saved.length() - 1) return 0;
        String network = saved.substring(0, split), ip = saved.substring(split + 1);
        int sameInterface = -1, sameIp = -1;
        for (int i = 0; i < live.size(); i++) {
            LanAddress entry = live.get(i);
            if (entry.network.equals(network)) {
                if (entry.ip.equals(ip)) return i;
                if (sameInterface < 0) sameInterface = i;
            }
            if (entry.ip.equals(ip) && sameIp < 0) sameIp = i;
        }
        // DHCP or an interface rename may change just one identifier. A temporary
        // fallback must never overwrite the user's choice.
        if (sameInterface >= 0) return sameInterface;
        return sameIp >= 0 ? sameIp : 0;
    }

    @Override public boolean equals(Object other) {
        if (!(other instanceof LanAddress)) return false;
        LanAddress address = (LanAddress) other;
        return network.equals(address.network) && ip.equals(address.ip);
    }

    @Override public int hashCode() {
        return 31 * network.hashCode() + ip.hashCode();
    }
}
