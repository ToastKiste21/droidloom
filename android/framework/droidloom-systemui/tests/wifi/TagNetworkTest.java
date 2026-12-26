/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.wifi;

/** Host test of TagNetwork: names and keys as Android writes them. */
public final class TagNetworkTest {
    private static void check(String ssid, String key, String name, String password) {
        TagNetwork network = TagNetwork.of(ssid, key);
        String was = network == null ? null : network.name + "/" + network.password;
        String expected = name == null ? null : name + "/" + password;
        if (!java.util.Objects.equals(was, expected))
            throw new AssertionError(was + " instead of " + expected);
    }

    public static void main(String[] args) {
        String hex = "ab".repeat(32);
        check("\"Guests\"", "\"long word\"", "Guests", "long word");
        check("\"Guests\"", hex, "Guests", hex);
        check("\"Guests\"", null, "Guests", null);
        check("\"a\"b\"", "\"\"quoted\"\"", "a\"b", "\"quoted\"");
        check("ff00", null, null, null);
        check("\"\"", null, null, null);
        check("\"", null, null, null);
        check(null, null, null, null);
    }
}
