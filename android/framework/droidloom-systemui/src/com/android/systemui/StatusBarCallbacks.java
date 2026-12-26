/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui;

import android.app.INotificationManager;
import android.app.ITransientNotificationCallback;
import android.app.StatusBarManager;
import android.content.ComponentName;
import android.graphics.drawable.Icon;
import android.os.IBinder;
import android.os.ParcelFileDescriptor;
import android.os.RemoteException;
import android.os.ServiceManager;
import android.widget.Toast;
import com.android.internal.statusbar.IAddTileResultCallback;
import com.android.systemui.compat.EmptyStatusBar;
import java.io.IOException;

public final class StatusBarCallbacks extends EmptyStatusBar {
    @Override public void requestAddTile(int uid, ComponentName component,
            CharSequence appName, CharSequence label, Icon icon,
            IAddTileResultCallback callback) throws RemoteException {
        Unsupported.report("quick settings tile");
        if (callback != null) callback.onTileRequest(StatusBarManager.TILE_ADD_REQUEST_RESULT_TILE_NOT_ADDED);
    }
    private final Toasts toasts;
    StatusBarCallbacks(Toasts.Host host) {
        toasts = new Toasts(host, (packageName, token) ->
                INotificationManager.Stub.asInterface(ServiceManager.getService("notification"))
                        .finishToken(packageName, token));
    }
    @Override public void showToast(int uid, String packageName, IBinder token, CharSequence text,
            IBinder windowToken, int duration, ITransientNotificationCallback callback,
            int displayId) throws RemoteException {
        toasts.show(uid, packageName, token, text, duration, callback);
    }
    @Override public void hideToast(String packageName, IBinder token) throws RemoteException {
        toasts.hide(packageName, token);
    }

    /**
     * The one text toast the host shows. NotificationManagerService queues toasts,
     * keeps their time and calls hideToast when it is over. It waits for the token,
     * so every toast gives it back exactly once, shown or not.
     */
    public static final class Toasts {
        public interface Host {
            /** Whether the host took it to show. */
            boolean showToast(int uid, String packageName, String text, boolean longer);
            void hideToast();
        }
        interface Tokens {
            void finish(String packageName, IBinder token) throws RemoteException;
        }
        private final Host host;
        private final Tokens tokens;
        private String packageName;
        private IBinder token;
        private ITransientNotificationCallback callback;
        Toasts(Host host, Tokens tokens) { this.host = host; this.tokens = tokens; }

        synchronized void show(int uid, String packageName, IBinder token, CharSequence text,
                int duration, ITransientNotificationCallback callback) throws RemoteException {
            if (this.token != null) finish();
            this.packageName = packageName;
            this.token = token;
            this.callback = callback;
            if (text == null || text.toString().isBlank() || !host.showToast(uid, packageName,
                    text.toString(), duration == Toast.LENGTH_LONG)) {
                finish();
            } else if (callback != null) {
                try { callback.onToastShown(); } catch (RemoteException gone) { }
            }
        }

        synchronized void hide(String packageName, IBinder token) throws RemoteException {
            if (this.token == null || !this.token.equals(token)
                    || !this.packageName.equals(packageName)) return;
            host.hideToast();
            finish();
        }

        private void finish() throws RemoteException {
            final IBinder done = token;
            final ITransientNotificationCallback told = callback;
            token = null;
            callback = null;
            try {
                if (told != null) told.onToastHidden();
            } catch (RemoteException gone) {
            } finally {
                tokens.finish(packageName, done);
            }
        }
    }
    @Override public void passThroughShellCommand(String[] args, ParcelFileDescriptor fd) {
        close(fd);
    }
    @Override public void dumpProto(String[] args, ParcelFileDescriptor fd) { close(fd); }
    private static void close(ParcelFileDescriptor fd) {
        if (fd != null) try { fd.close(); } catch (IOException ignored) {}
    }
}
