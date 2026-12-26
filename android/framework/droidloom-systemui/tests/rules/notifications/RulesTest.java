/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui.notifications;

import android.app.Notification;
import android.app.NotificationManager;

/** Host JVM check of what counts as ringing and as hidden on the lock screen. */
public final class RulesTest {
    private static final int HIGH = NotificationManager.IMPORTANCE_HIGH;

    private static void ringing(String wanted, String category, int callType, boolean fullScreen,
            int importance, boolean quiet) {
        String actual = NotificationBridge.Rules.ringing(category, callType, fullScreen,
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
    public static void main(String[] args) {
        String call = Notification.CATEGORY_CALL, alarm = Notification.CATEGORY_ALARM;
        int unknown = Notification.CallStyle.CALL_TYPE_UNKNOWN;
        int incoming = Notification.CallStyle.CALL_TYPE_INCOMING;
        ringing("call", call, incoming, true, HIGH, false);
        // CallStyle says it by itself; a foreground service may post it without the intent.
        ringing("call", null, incoming, false, HIGH, false);
        ringing("call", call, unknown, true, HIGH, false);
        ringing("alarm", alarm, unknown, true, HIGH, false);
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
