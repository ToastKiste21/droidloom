/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.wifi;

/** A network as Android keeps it, in the words of the host. Plain Java, for the host test. */
final class TagNetwork {
    final String name;
    /** Null for an open network. */
    final String password;

    private TagNetwork(String name, String password) {
        this.name = name;
        this.password = password;
    }

    /**
     * Android quotes names and passphrases, and writes in bare hex a name that
     * is no text and a key that is no passphrase. Null for a name that is no text.
     */
    static TagNetwork of(String ssid, String key) {
        String name = unquoted(ssid);
        if (name == null || name.isEmpty()) return null;
        if (key == null || key.isEmpty()) return new TagNetwork(name, null);
        String passphrase = unquoted(key);
        return new TagNetwork(name, passphrase != null ? passphrase : key);
    }

    private static String unquoted(String text) {
        int end = text == null ? 0 : text.length() - 1;
        return end > 0 && text.charAt(0) == '"' && text.charAt(end) == '"'
                ? text.substring(1, end) : null;
    }
}
