/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.wifi;

import android.content.Context;
import android.net.wifi.WifiConfiguration;
import android.net.wifi.WifiManager;
import android.os.Handler;
import android.os.Process;
import android.os.UserHandle;
import android.util.Log;
import com.android.droidloom.runtime.HostChannel;
import java.nio.charset.StandardCharsets;
import java.util.HashSet;
import java.util.List;
import java.util.Set;
import org.json.JSONObject;

/**
 * Hands the network of an NFC tag to the host. When the user taps Connect,
 * Android's NFC service saves the tag's network and joins it, which this Wi-Fi
 * cannot: it only reaches "Droidloom". The host joins it instead, and Android
 * forgets it and goes back. Only what the NFC service saved is handed over,
 * never a network of an app.
 */
final class TagNetworks {
    private static final String TAG = "DroidloomWifi";
    /** The NFC service joins right after it saved; forgotten before, it would report a failure. */
    private static final long FORGET_MS = 1500;

    private final WifiManager wifi;
    private final Handler main;
    private final Runnable back;
    /** Never cleared: Android lists one network once per security type, and reuses no ID. */
    private final Set<Integer> handed = new HashSet<>();
    private boolean started;

    TagNetworks(Context context, Handler main, Runnable back) {
        wifi = context.getSystemService(WifiManager.class);
        this.main = main;
        this.back = back;
    }

    void check() {
        List<WifiConfiguration> saved = wifi.getConfiguredNetworks();
        // None until Wi-Fi has read its store.
        if (saved.isEmpty()) return;
        boolean first = !started;
        started = true;
        for (WifiConfiguration config : saved) {
            if (UserHandle.getAppId(config.creatorUid) != Process.NFC_UID) continue;
            int id = config.networkId;
            if (!handed.add(id)) continue;
            // One from before this start: the user asked for it long ago.
            if (first) {
                forget(id);
                continue;
            }
            hand(id);
            main.postDelayed(() -> {
                forget(id);
                back.run();
            }, FORGET_MS);
        }
    }

    private void forget(int id) {
        if (!wifi.removeNetwork(id)) Log.w(TAG, "the network of a tag stays saved");
    }

    private void hand(int id) {
        List<WifiConfiguration> saved = wifi.getPrivilegedConfiguredNetworks();
        if (saved == null) saved = List.of();
        for (WifiConfiguration config : saved) {
            if (config.networkId != id) continue;
            TagNetwork network = TagNetwork.of(config.SSID, config.preSharedKey);
            if (network == null) break;
            Thread worker = new Thread(() -> send(network), "droidloom-wifi");
            worker.setDaemon(true);
            worker.start();
            return;
        }
        Log.w(TAG, "the network of a tag cannot be read");
    }

    private static void send(TagNetwork network) {
        try (HostChannel host = HostChannel.open(HostChannel.WIFI)) {
            JSONObject request = new JSONObject().put("name", network.name);
            if (network.password != null) request.put("password", network.password);
            host.getOutputStream().write(request.toString().getBytes(StandardCharsets.UTF_8));
            Log.i(TAG, "the host joins the network of a tag");
        } catch (Exception error) {
            Log.w(TAG, "The host took no network: " + error.getClass().getSimpleName());
        }
    }
}
