/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui;

import android.app.ITransientNotificationCallback;
import android.os.IBinder;
import java.lang.reflect.Proxy;
import java.util.ArrayList;
import java.util.List;

/** Host JVM check: every toast ends exactly once, whatever the host does with it. */
public final class ToastsTest {
    private static final List<String> events = new ArrayList<>();
    private static boolean hostTakes = true;

    private static void expect(String what, String... wanted) {
        if (!events.equals(List.of(wanted))) throw new AssertionError(what + ": " + events);
        events.clear();
    }
    private static IBinder token(String name) {
        return (IBinder) Proxy.newProxyInstance(ToastsTest.class.getClassLoader(),
                new Class<?>[] {IBinder.class}, (proxy, method, args) -> switch (method.getName()) {
                    case "toString" -> name;
                    case "equals" -> proxy == args[0];
                    case "hashCode" -> name.hashCode();
                    default -> throw new AssertionError(method.getName());
                });
    }
    private static ITransientNotificationCallback callback(String name) {
        return new ITransientNotificationCallback() {
            @Override public void onToastShown() { events.add("shown " + name); }
            @Override public void onToastHidden() { events.add("hidden " + name); }
            @Override public IBinder asBinder() { return null; }
        };
    }
    public static void main(String[] args) throws Exception {
        StatusBarCallbacks.Toasts toasts = new StatusBarCallbacks.Toasts(
                new StatusBarCallbacks.Toasts.Host() {
                    @Override public boolean showToast(int uid, String packageName, String text,
                            boolean longer) {
                        if (hostTakes) events.add("host " + text + (longer ? " long" : ""));
                        return hostTakes;
                    }
                    @Override public void hideToast() { events.add("host hides"); }
                }, (packageName, token) -> events.add("finish " + token));
        IBinder a = token("a"), b = token("b"), c = token("c");

        toasts.show(10001, "app", a, "Copied", 0, callback("a"));
        expect("a toast the host takes is up until Android ends it", "host Copied", "shown a");
        toasts.hide("app", b);
        toasts.hide("other", a);
        expect("only its own app and token end it");
        toasts.hide("app", a);
        expect("Android's end", "host hides", "hidden a", "finish a");
        toasts.hide("app", a);
        expect("an end comes once");

        toasts.show(10001, "app", a, "One", 0, callback("a"));
        toasts.show(10001, "app", b, "Two", 1, null);
        expect("the next one ends the last", "host One", "shown a", "hidden a", "finish a",
                "host Two long");
        toasts.hide("app", b);
        expect("a toast without a callback", "host hides", "finish b");

        toasts.show(10001, "app", c, "  ", 0, callback("c"));
        expect("a blank toast", "hidden c", "finish c");
        hostTakes = false;
        toasts.show(10001, "app", c, "Unseen", 0, callback("c"));
        expect("a toast the host does not take", "hidden c", "finish c");
        System.out.println("ToastsTest: passed");
    }
}
