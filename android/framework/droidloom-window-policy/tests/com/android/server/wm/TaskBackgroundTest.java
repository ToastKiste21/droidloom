/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.server.wm;

/** Host JVM check of when a task counts as having left the front by itself. */
public final class TaskBackgroundTest {
    private static final long SETTLE = DroidloomTaskBackend.Background.SETTLE_MS;

    private static void check(boolean condition, String message) {
        if (!condition) throw new AssertionError(message);
    }
    private static DroidloomTaskBackend.Background shown() {
        DroidloomTaskBackend.Background task = new DroidloomTaskBackend.Background();
        check(task.update(true, false, false, 0) == 0 && !task.away(), "a task in front is not away");
        return task;
    }
    public static void main(String[] args) {
        DroidloomTaskBackend.Background task = shown();
        check(task.update(false, false, true, 1000) == SETTLE && !task.away(), "it has to settle");
        check(task.update(false, false, true, 1100) == SETTLE - 100 && !task.away(), "still settling");
        check(task.update(false, false, true, 1000 + SETTLE) == 0 && task.away(), "moveTaskToBack");
        check(task.update(false, false, true, 9000) == 0 && task.away(), "it stays away, without a timer");
        // The host hides the window it minimized.
        check(task.update(false, true, true, 9100) == 0 && !task.away(), "now the host hides it");
        // The overview shows it again: Android has yet to bring it to the front.
        check(task.update(false, false, true, 9200) == 0, "a restored task waits for the front");
        check(task.update(false, false, true, 99000) == 0 && !task.away(), "for as long as it takes");
        check(task.update(true, false, false, 99100) == 0 && !task.away(), "back in front");

        task = shown();
        task.update(false, false, true, 1000);
        task.update(true, false, false, 1200);
        check(task.update(false, false, true, 2000) == SETTLE && !task.away(),
                "passing through home between two apps starts over");
        // Another app in front, sleep or the lock screen: home is not what the user sees.
        task = shown();
        task.update(false, false, true, 1000);
        check(task.update(false, false, false, 1200) == 0, "no timer behind the lock screen");
        check(task.update(false, false, false, 9000) == 0 && !task.away(), "nor ever away there");
        // The host hid it, by the user's minimize or the lock screen.
        task = shown();
        check(task.update(false, true, true, 1000) == 0 && !task.away(), "hidden by the host");
        // Never shown: a launch that has not drawn yet.
        task = new DroidloomTaskBackend.Background();
        check(task.update(false, false, true, 1000) == 0
                && task.update(false, false, true, 9000) == 0 && !task.away(), "never shown");
        System.out.println("TaskBackgroundTest: passed");
    }
}
