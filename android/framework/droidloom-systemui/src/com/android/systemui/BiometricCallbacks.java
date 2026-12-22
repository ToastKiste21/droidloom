/* Copyright 2026 Droidloom. SPDX-License-Identifier: GPL-3.0-or-later */
package com.android.systemui;

import android.hardware.biometrics.BiometricPrompt;
import android.hardware.biometrics.IBiometricService;
import android.hardware.biometrics.IBiometricSysuiCallback;
import android.hardware.biometrics.IBiometricSysuiEvents;
import android.hardware.biometrics.PromptInfo;
import android.os.Binder;
import android.os.Parcel;
import android.os.Process;
import android.os.RemoteException;
import android.os.ServiceManager;
import android.util.Log;
import android.view.SurfaceControlViewHost.SurfacePackage;
import com.android.systemui.biometrics.HostCredential;
import com.android.systemui.biometrics.HostFingerprint;

/** BiometricService's prompts, which Android 17 QPR2 moved out of IStatusBar. */
final class BiometricCallbacks extends IBiometricSysuiEvents.Stub {
    /** BiometricService publishes "biometric" before SystemUI starts; a cell without it has no prompts. */
    void register() {
        IBiometricService service =
                IBiometricService.Stub.asInterface(ServiceManager.getService("biometric"));
        if (service == null) {
            Log.w("DroidloomSystemUI", "No biometric service; prompts stay unanswered");
            return;
        }
        try {
            service.registerSysuiEvents(this);
        } catch (RemoteException error) {
            throw error.rethrowFromSystemServer();
        }
    }

    @Override public boolean onTransact(int code, Parcel data, Parcel reply, int flags)
            throws RemoteException {
        if (Binder.getCallingUid() != Process.SYSTEM_UID) {
            throw new SecurityException("Only system_server drives biometric prompts");
        }
        return super.onTransact(code, data, reply, flags);
    }

    /**
     * The host shows both ways through: the fingerprint sensor, and its own screen lock where the
     * app accepts the device credential, the Android credential being Droidloom's own. With both,
     * the host's screen lock waits behind the fingerprint until the user asks for it, and a
     * matching finger ends it. A prompt with neither cancels without credential attestation.
     * SystemUI opens no window.
     */
    @Override public void showAuthenticationDialog(PromptInfo info,
            IBiometricSysuiCallback receiver, int[] sensors, boolean credentialAllowed,
            boolean requireConfirmation, int userId, long operationId, String packageName,
            long requestId) throws RemoteException {
        if (receiver == null) return;
        boolean fingerprint = sensors != null && sensors.length > 0;
        boolean credential = credentialAllowed && HostCredential.show(
                info, receiver, userId, operationId, packageName, requestId, fingerprint);
        if (fingerprint) {
            HostFingerprint.show(receiver, requireConfirmation, requestId, credential);
        } else if (!credential) {
            Unsupported.report("credential prompt");
            receiver.onDialogDismissed(BiometricPrompt.DISMISSED_REASON_USER_CANCEL, null);
        }
    }
    @Override public void onBiometricAuthenticated(int modality) {
        long requestId = HostFingerprint.authenticated();
        // BiometricService asks no hide for a dialog SystemUI dismissed itself.
        if (requestId != 0) HostCredential.hide(requestId);
    }
    @Override public void onBiometricError(int modality, int error, int vendorCode) {
        HostFingerprint.error(error);
    }
    @Override public void hideAuthenticationDialog(long requestId) {
        HostFingerprint.hide(requestId);
        HostCredential.hide(requestId);
    }
    @Override public void onBiometricHelp(int modality, String message) { }
    // The dialog has no window of its own: nothing to embed, delay or move.
    @Override public void onSurfacePackageAvailable(long requestId, SurfacePackage surfacePackage,
            int width, int height) {
        if (surfacePackage != null) surfacePackage.release();
    }
    @Override public void resumeAuthentication(long sessionId) { }
    @Override public void pauseAuthentication(long sessionId) { }
    @Override public void setIsAuthenticationDelayed(long sessionId, boolean isDelayed) { }
    @Override public void onNextTranslationOffsetUpdated(long requestId, int offset) { }
}
