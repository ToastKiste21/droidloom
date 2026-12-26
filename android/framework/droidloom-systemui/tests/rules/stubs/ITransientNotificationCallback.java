/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package android.app;

/** The framework's jar has no code to run on a host JVM. */
public interface ITransientNotificationCallback {
    void onToastShown() throws android.os.RemoteException;
    void onToastHidden() throws android.os.RemoteException;
    android.os.IBinder asBinder();
}
