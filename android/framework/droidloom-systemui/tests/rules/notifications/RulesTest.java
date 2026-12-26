/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.notifications;

import android.app.Notification;
import android.app.NotificationManager;

/** Host JVM check of what counts as ringing and as hidden on the lock screen. */
public final class RulesTest {
    private static final int HIGH = NotificationManager.IMPORTANCE_HIGH;

    private static void ringing(String wanted, String category, int callType, boolean fullScreen,
            int importance, boolean quiet) {
        ringing(wanted, category, callType != Notification.CallStyle.CALL_TYPE_UNKNOWN, callType,
                fullScreen, importance, quiet);
    }
    private static void ringing(String wanted, String category, boolean callStyle, int callType,
            boolean fullScreen, int importance, boolean quiet) {
        String actual = NotificationBridge.Rules.ringing(category, callStyle, callType, fullScreen,
                importance, quiet);
        if (!actual.equals(wanted)) {
            throw new AssertionError(category + " " + callType + " " + fullScreen + " " + importance
                    + " " + quiet + ": " + actual);
        }
    }
    private static void visibility(String wanted, int app, int override) {
        String actual = NotificationBridge.Rules.visibility(app, override);
        if (!actual.equals(wanted)) throw new AssertionError(app + " " + override + ": " + actual);
    }
    private static void check(boolean right, String what) {
        if (!right) throw new AssertionError(what);
    }
    private static int bytes(String value) {
        return value.getBytes(java.nio.charset.StandardCharsets.UTF_8).length;
    }
    /** What an app chooses freely stays inside the host's limits, which are in bytes. */
    private static void limits() {
        check(NotificationBridge.Rules.category(null).isEmpty(), "no category");
        check(NotificationBridge.Rules.category("call").equals("call"), "category");
        check(NotificationBridge.Rules.category("\u00fc".repeat(64)).equals("\u00fc".repeat(32)),
                "umlauts");
        String faces = NotificationBridge.Rules.category("a" + "\ud83d\ude00".repeat(40));
        check(faces.equals("a" + "\ud83d\ude00".repeat(15)), "whole characters");
        String wide = "0|test.app|g:" + "\u4e16".repeat(400);
        String group = NotificationBridge.Rules.group(wide);
        check(bytes(group) <= 512 && group.equals(NotificationBridge.Rules.group(wide)), "group");
        check(!group.equals(NotificationBridge.Rules.group(wide + "x")), "two long groups");
        check(NotificationBridge.Rules.group("0|test.app|g:chat").equals("0|test.app|g:chat"),
                "short group");
        check(NotificationBridge.Rules.fits("k".repeat(2048)), "key");
        check(!NotificationBridge.Rules.fits("k".repeat(2049)), "long key");
        check(!NotificationBridge.Rules.fits("\u00fc".repeat(1025)), "long key in bytes");
        check(!NotificationBridge.Rules.fits("a\0b"), "NUL in a key");
    }
    public static void main(String[] args) {
        limits();
        String call = Notification.CATEGORY_CALL, alarm = Notification.CATEGORY_ALARM;
        int unknown = Notification.CallStyle.CALL_TYPE_UNKNOWN;
        int incoming = Notification.CallStyle.CALL_TYPE_INCOMING;
        ringing("call", call, incoming, true, HIGH, false);
        // CallStyle says it by itself; a foreground service may post it without the intent.
        ringing("call", null, incoming, false, HIGH, false);
        ringing("call", call, unknown, true, HIGH, false);
        ringing("alarm", alarm, unknown, true, HIGH, false);
        // The bare extra without the style is any app's to write.
        ringing("", call, false, incoming, false, HIGH, false);
        ringing("", null, false, incoming, true, HIGH, false);
        // A call going on or being screened, and one that never asked for the screen.
        ringing("", call, Notification.CallStyle.CALL_TYPE_ONGOING, true, HIGH, false);
        ringing("", call, Notification.CallStyle.CALL_TYPE_SCREENING, true, HIGH, false);
        ringing("", call, unknown, false, HIGH, false);
        ringing("", alarm, unknown, false, HIGH, false);
        ringing("", Notification.CATEGORY_MESSAGE, unknown, true, HIGH, false);
        // The user made the channel silent, or do not disturb holds the call back.
        ringing("", call, incoming, true, NotificationManager.IMPORTANCE_LOW, false);
        ringing("", call, incoming, true, HIGH, true);

        int none = NotificationManager.VISIBILITY_NO_OVERRIDE;
        int shown = Notification.VISIBILITY_PUBLIC, content = Notification.VISIBILITY_PRIVATE;
        int secret = Notification.VISIBILITY_SECRET;
        visibility("", shown, none);
        visibility("", content, none);
        visibility("secret", secret, none);
        visibility("private", content, content);
        visibility("", shown, content);
        visibility("secret", shown, secret);
        visibility("secret", content, secret);
        System.out.println("RulesTest: passed");
    }
}
