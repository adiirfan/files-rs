package dev.filesrs.app;

import android.Manifest;
import android.app.NativeActivity;
import android.content.ContentUris;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.database.Cursor;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.Rect;
import android.hardware.biometrics.BiometricManager;
import android.hardware.biometrics.BiometricPrompt;
import android.media.ThumbnailUtils;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.CancellationSignal;
import android.os.Environment;
import android.os.StatFs;
import android.os.storage.StorageManager;
import android.os.storage.StorageVolume;
import android.provider.MediaStore;
import android.provider.Settings;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyPermanentlyInvalidatedException;
import android.security.keystore.KeyProperties;
import android.util.Size;
import android.text.Editable;
import android.text.InputType;
import android.text.Selection;
import android.view.HapticFeedbackConstants;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowManager;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;
import android.view.inputmethod.TextAttribute;
import android.webkit.MimeTypeMap;

import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.security.KeyStore;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/** Thin Android NativeActivity bridge; all UI rendering and file/network/cloud logic lives in Rust (libfiles). */
public class MainActivity extends NativeActivity {
    static { System.loadLibrary("files"); }

    private static final String VAULT_BIO_ALIAS = "holo_vault_bio_key_v1";
    private static final String VAULT_BIO_FILE = "vault_bio.bin";

    private View input;
    private final Editable text = Editable.Factory.getInstance().newEditable("");
    private volatile boolean biometricPromptActive = false;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Updater.onUpdate(Updater.IDLE, Updater.myVersion(this), 0);
        getWindow().getDecorView().setOnApplyWindowInsetsListener((v, insets) -> {
            if (Build.VERSION.SDK_INT >= 30) {
                android.graphics.Insets i = insets.getInsets(
                        android.view.WindowInsets.Type.systemBars() | android.view.WindowInsets.Type.displayCutout());
                onInsets(i.top, i.bottom, i.left, i.right);
            } else {
                onInsets(insets.getStableInsetTop(), insets.getStableInsetBottom(),
                        insets.getStableInsetLeft(), insets.getStableInsetRight());
            }
            return v.onApplyWindowInsets(insets);
        });
        input = new View(this) {
            @Override public boolean onCheckIsTextEditor() { return true; }
            @Override public InputConnection onCreateInputConnection(EditorInfo info) {
                info.inputType = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS;
                info.imeOptions = EditorInfo.IME_ACTION_DONE | EditorInfo.IME_FLAG_NO_FULLSCREEN;
                return new Bridge(this, text);
            }
        };
        input.setFocusableInTouchMode(true);
        addContentView(input, new ViewGroup.LayoutParams(1, 1));
        if (Build.VERSION.SDK_INT >= 33) {
            getOnBackInvokedDispatcher().registerOnBackInvokedCallback(
                    android.window.OnBackInvokedDispatcher.PRIORITY_DEFAULT,
                    MainActivity::onBack
            );
        }
        handleOAuthIntent(getIntent());
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        handleOAuthIntent(intent);
    }

    private void handleOAuthIntent(Intent intent) {
        if (intent == null) return;
        Uri data = intent.getData();
        if (data != null && "filesrs".equals(data.getScheme())) {
            onOAuthCallback(data.toString());
        }
    }

    public boolean hasStoragePermission() {
        if (Build.VERSION.SDK_INT >= 30) {
            return Environment.isExternalStorageManager();
        }
        return checkSelfPermission(Manifest.permission.READ_EXTERNAL_STORAGE) == PackageManager.PERMISSION_GRANTED
                && checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE) == PackageManager.PERMISSION_GRANTED;
    }

    public void requestStoragePermission() {
        runOnUiThread(() -> {
            if (Build.VERSION.SDK_INT >= 30) {
                try {
                    Intent i = new Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                            Uri.parse("package:" + getPackageName()));
                    startActivity(i);
                } catch (RuntimeException e) {
                    try {
                        startActivity(new Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION));
                    } catch (RuntimeException ignored) {}
                }
            } else {
                requestPermissions(new String[] {
                        Manifest.permission.READ_EXTERNAL_STORAGE,
                        Manifest.permission.WRITE_EXTERNAL_STORAGE
                }, 101);
            }
        });
    }

    /** Returns mounted local storage volumes as "id\tname\tpath\tused\ttotal\tremovable\n". */
    public String storageVolumes() {
        StringBuilder out = new StringBuilder();
        try {
            StorageManager sm = (StorageManager) getSystemService(STORAGE_SERVICE);
            List<StorageVolume> vols = sm.getStorageVolumes();
            int idx = 0;
            for (StorageVolume v : vols) {
                File dir = Build.VERSION.SDK_INT >= 30 ? v.getDirectory() : null;
                if (dir == null && v.isPrimary()) dir = Environment.getExternalStorageDirectory();
                if (dir == null || !dir.exists()) continue;
                String name = v.isPrimary() ? "Internal Storage" : v.getDescription(this);
                if (name == null || name.isEmpty()) name = v.isRemovable() ? "External Storage" : "Internal Storage";
                long total = 0, used = 0;
                try {
                    StatFs sf = new StatFs(dir.getAbsolutePath());
                    total = sf.getTotalBytes();
                    used = total - sf.getAvailableBytes();
                } catch (RuntimeException ignored) {}
                String id = v.isPrimary() ? "internal" : "vol" + idx;
                out.append(id).append('\t')
                   .append(name.replace('\t', ' ').replace('\n', ' ')).append('\t')
                   .append(dir.getAbsolutePath()).append('\t')
                   .append(used).append('\t')
                   .append(total).append('\t')
                   .append(v.isRemovable() ? '1' : '0').append('\n');
                idx++;
            }
        } catch (RuntimeException ignored) {}
        if (out.length() == 0) {
            File ext = Environment.getExternalStorageDirectory();
            long total = 0, used = 0;
            try {
                StatFs sf = new StatFs(ext.getAbsolutePath());
                total = sf.getTotalBytes();
                used = total - sf.getAvailableBytes();
            } catch (RuntimeException ignored) {}
            out.append("internal\tInternal Storage\t").append(ext.getAbsolutePath())
               .append('\t').append(used).append('\t').append(total).append("\t0\n");
        }
        return out.toString();
    }

    private Uri mediaStoreUri(File file, String mime) {
        if (mime == null) return null;
        Uri collection = null;
        if (mime.startsWith("image/")) collection = MediaStore.Images.Media.EXTERNAL_CONTENT_URI;
        else if (mime.startsWith("video/")) collection = MediaStore.Video.Media.EXTERNAL_CONTENT_URI;
        else if (mime.startsWith("audio/")) collection = MediaStore.Audio.Media.EXTERNAL_CONTENT_URI;
        if (collection == null) return null;
        try (Cursor c = getContentResolver().query(
                collection,
                new String[] { MediaStore.MediaColumns._ID },
                MediaStore.MediaColumns.DATA + "=?",
                new String[] { file.getAbsolutePath() },
                null)) {
            if (c != null && c.moveToFirst()) {
                return ContentUris.withAppendedId(collection, c.getLong(0));
            }
        } catch (RuntimeException ignored) {}
        return null;
    }

    public boolean openFile(String path) {
        try {
            File f = new File(path);
            if (!f.exists()) return false;
            String mime = mimeFor(path);
            Uri uri = mediaStoreUri(f, mime);
            if (uri == null) uri = LocalFileProvider.uriForFile(f);
            Intent i = new Intent(Intent.ACTION_VIEW);
            i.setDataAndType(uri, mime);
            i.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_ACTIVITY_NEW_TASK);
            Intent chooser = Intent.createChooser(i, null);
            chooser.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_ACTIVITY_NEW_TASK);
            runOnUiThread(() -> {
                try { startActivity(chooser); }
                catch (RuntimeException ignored) {}
            });
            return true;
        } catch (RuntimeException e) {
            return false;
        }
    }

    public boolean shareFiles(String newlinePaths) {
        try {
            ArrayList<Uri> uris = new ArrayList<>();
            String firstMime = "*/*";
            for (String p : newlinePaths.split("\n")) {
                if (p.isEmpty()) continue;
                File f = new File(p);
                if (f.isFile()) {
                    if (uris.isEmpty()) firstMime = mimeFor(p);
                    uris.add(LocalFileProvider.uriForFile(f));
                }
            }
            if (uris.isEmpty()) return false;
            Intent i = new Intent(uris.size() == 1 ? Intent.ACTION_SEND : Intent.ACTION_SEND_MULTIPLE);
            i.setType(uris.size() == 1 ? firstMime : "*/*");
            if (uris.size() == 1) i.putExtra(Intent.EXTRA_STREAM, uris.get(0));
            else i.putParcelableArrayListExtra(Intent.EXTRA_STREAM, uris);
            i.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_ACTIVITY_NEW_TASK);
            runOnUiThread(() -> {
                try { startActivity(Intent.createChooser(i, "Share").addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)); }
                catch (RuntimeException ignored) {}
            });
            return true;
        } catch (RuntimeException e) {
            return false;
        }
    }

    public void openUrl(String url) {
        runOnUiThread(() -> {
            try {
                startActivity(new Intent(Intent.ACTION_VIEW, Uri.parse(url)).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
            } catch (RuntimeException ignored) {}
        });
    }

    /** Decode a square premultiplied RGBA video thumbnail off-thread for Rust's GPU atlas. */
    public byte[] videoThumbnail(String path, int size) {
        Bitmap src = null, out = null;
        try {
            File f = new File(path);
            if (!f.isFile()) return null;
            if (Build.VERSION.SDK_INT >= 29) {
                src = ThumbnailUtils.createVideoThumbnail(f, new Size(size, size), null);
            } else {
                src = ThumbnailUtils.createVideoThumbnail(path, MediaStore.Video.Thumbnails.MINI_KIND);
            }
            if (src == null) return null;
            out = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888);
            Canvas canvas = new Canvas(out);
            int w = src.getWidth(), h = src.getHeight(), s = Math.min(w, h);
            Rect r = new Rect((w - s) / 2, (h - s) / 2, (w - s) / 2 + s, (h - s) / 2 + s);
            canvas.drawBitmap(src, r, new Rect(0, 0, size, size), new Paint(Paint.FILTER_BITMAP_FLAG));
            java.nio.ByteBuffer buf = java.nio.ByteBuffer.allocate(size * size * 4);
            out.copyPixelsToBuffer(buf);
            return buf.array();
        } catch (Exception | OutOfMemoryError e) {
            return null;
        } finally {
            if (src != null) src.recycle();
            if (out != null) out.recycle();
        }
    }

    private static String mimeFor(String path) {
        int dot = path.lastIndexOf('.');
        if (dot >= 0 && dot + 1 < path.length()) {
            String ext = path.substring(dot + 1).toLowerCase();
            if ("apk".equals(ext)) return "application/vnd.android.package-archive";
            String m = MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext);
            if (m != null) return m;
        }
        return "*/*";
    }

    public void showKeyboard(boolean show) {
        runOnUiThread(() -> {
            InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
            if (show) { input.requestFocus(); imm.showSoftInput(input, 0); }
            else {
                imm.hideSoftInputFromWindow(input.getWindowToken(), 0);
                input.clearFocus();
            }
        });
    }

    public void setText(String initial) {
        runOnUiThread(() -> {
            BaseInputConnection.removeComposingSpans(text);
            text.replace(0, text.length(), initial == null ? "" : initial);
            Selection.setSelection(text, text.length());
            ((InputMethodManager) getSystemService(INPUT_METHOD_SERVICE)).restartInput(input);
            onText(text.toString(), text.length(), text.length(), -1, -1);
        });
    }

    public void clearText() { setText(""); }

    public void buzz() {
        runOnUiThread(() -> getWindow().getDecorView().performHapticFeedback(HapticFeedbackConstants.LONG_PRESS));
    }

    public void checkForUpdate() { runOnUiThread(() -> Updater.check(this)); }
    public void installUpdate() { runOnUiThread(() -> Updater.install(this)); }

    // --- Private Vault: FLAG_SECURE, Zero-Temp-File Open, & Hardware TEE BiometricPrompt ---

    public void setSecureScreen(boolean secure) {
        runOnUiThread(() -> {
            if (secure) {
                getWindow().addFlags(WindowManager.LayoutParams.FLAG_SECURE);
            } else {
                getWindow().clearFlags(WindowManager.LayoutParams.FLAG_SECURE);
            }
        });
    }

    public boolean isBiometricPromptActive() {
        return biometricPromptActive;
    }

    public boolean openVaultUrl(String url, String mime) {
        try {
            Intent i = new Intent(Intent.ACTION_VIEW);
            i.setDataAndType(Uri.parse(url), mime == null || mime.isEmpty() ? "*/*" : mime);
            i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            Intent chooser = Intent.createChooser(i, null);
            chooser.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            runOnUiThread(() -> {
                try { startActivity(chooser); }
                catch (RuntimeException ignored) {}
            });
            return true;
        } catch (RuntimeException e) {
            return false;
        }
    }

    public boolean openVaultPipe(String vaultId, String fileName, String mime) {
        try {
            Uri uri = LocalFileProvider.uriForVault(vaultId, fileName);
            Intent i = new Intent(Intent.ACTION_VIEW);
            i.setDataAndType(uri, mime == null || mime.isEmpty() ? mimeFor(fileName) : mime);
            i.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_ACTIVITY_NEW_TASK);
            Intent chooser = Intent.createChooser(i, null);
            chooser.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_ACTIVITY_NEW_TASK);
            runOnUiThread(() -> {
                try { startActivity(chooser); }
                catch (RuntimeException ignored) {}
            });
            return true;
        } catch (RuntimeException e) {
            return false;
        }
    }

    public boolean canUseBiometrics() {
        if (Build.VERSION.SDK_INT < 28) return false;
        if (Build.VERSION.SDK_INT >= 30) {
            BiometricManager bm = getSystemService(BiometricManager.class);
            return bm != null && bm.canAuthenticate(BiometricManager.Authenticators.BIOMETRIC_STRONG)
                    == BiometricManager.BIOMETRIC_SUCCESS;
        }
        return getPackageManager().hasSystemFeature(PackageManager.FEATURE_FINGERPRINT);
    }

    public boolean hasVaultBiometric() {
        return canUseBiometrics() && new File(getFilesDir(), VAULT_BIO_FILE).isFile();
    }

    public void clearVaultBiometric() {
        File f = new File(getFilesDir(), VAULT_BIO_FILE);
        if (f.exists()) f.delete();
        try {
            KeyStore ks = KeyStore.getInstance("AndroidKeyStore");
            ks.load(null);
            if (ks.containsAlias(VAULT_BIO_ALIAS)) ks.deleteEntry(VAULT_BIO_ALIAS);
        } catch (Exception ignored) {}
    }

    private SecretKey getOrCreateBioKey(boolean recreate) throws Exception {
        KeyStore ks = KeyStore.getInstance("AndroidKeyStore");
        ks.load(null);
        if (recreate && ks.containsAlias(VAULT_BIO_ALIAS)) {
            ks.deleteEntry(VAULT_BIO_ALIAS);
        }
        if (ks.containsAlias(VAULT_BIO_ALIAS)) {
            return (SecretKey) ks.getKey(VAULT_BIO_ALIAS, null);
        }
        KeyGenerator kg = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore");
        KeyGenParameterSpec.Builder spec = new KeyGenParameterSpec.Builder(
                VAULT_BIO_ALIAS,
                KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .setUserAuthenticationRequired(true)
                .setInvalidatedByBiometricEnrollment(true);
        if (Build.VERSION.SDK_INT >= 30) {
            spec.setUserAuthenticationParameters(0, KeyProperties.AUTH_BIOMETRIC_STRONG);
        }
        kg.init(spec.build());
        return kg.generateKey();
    }

    public void enrollVaultBiometric(byte[] masterKey32) {
        if (Build.VERSION.SDK_INT < 28 || masterKey32 == null || masterKey32.length != 32 || !canUseBiometrics()) {
            onVaultBioResult(0, null, "Biometrics unavailable");
            return;
        }
        final byte[] keyCopy = Arrays.copyOf(masterKey32, 32);
        runOnUiThread(() -> {
            try {
                SecretKey sk = getOrCreateBioKey(true);
                Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
                cipher.init(Cipher.ENCRYPT_MODE, sk);

                BiometricPrompt prompt = new BiometricPrompt.Builder(this)
                        .setTitle("Enable Fingerprint Unlock")
                        .setSubtitle("Lock your Private Vault key in hardware TEE")
                        .setNegativeButton("Skip", getMainExecutor(), (d, w) -> {
                            Arrays.fill(keyCopy, (byte) 0);
                            biometricPromptActive = false;
                            onVaultBioResult(0, null, "");
                        })
                        .build();
                biometricPromptActive = true;
                prompt.authenticate(new BiometricPrompt.CryptoObject(cipher), new CancellationSignal(),
                        getMainExecutor(), new BiometricPrompt.AuthenticationCallback() {
                            @Override
                            public void onAuthenticationSucceeded(BiometricPrompt.AuthenticationResult res) {
                                biometricPromptActive = false;
                                try {
                                    Cipher c = res.getCryptoObject().getCipher();
                                    byte[] iv = c.getIV();
                                    byte[] ct = c.doFinal(keyCopy);
                                    File tmp = new File(getFilesDir(), VAULT_BIO_FILE + ".tmp");
                                    File dst = new File(getFilesDir(), VAULT_BIO_FILE);
                                    try (FileOutputStream fos = new FileOutputStream(tmp)) {
                                        fos.write(iv.length);
                                        fos.write(iv);
                                        fos.write(ct);
                                    }
                                    tmp.renameTo(dst);
                                    onVaultBioResult(1, null, "");
                                } catch (Exception e) {
                                    onVaultBioResult(0, null, "Fingerprint setup failed");
                                } finally {
                                    Arrays.fill(keyCopy, (byte) 0);
                                }
                            }
                            @Override
                            public void onAuthenticationError(int code, CharSequence err) {
                                biometricPromptActive = false;
                                Arrays.fill(keyCopy, (byte) 0);
                                onVaultBioResult(0, null, err != null ? err.toString() : "");
                            }
                        });
            } catch (Exception e) {
                biometricPromptActive = false;
                Arrays.fill(keyCopy, (byte) 0);
                onVaultBioResult(0, null, "Fingerprint setup unavailable");
            }
        });
    }

    public void unlockVaultBiometric() {
        if (Build.VERSION.SDK_INT < 28 || !hasVaultBiometric()) {
            onVaultBioResult(3, null, "");
            return;
        }
        runOnUiThread(() -> {
            try {
                File f = new File(getFilesDir(), VAULT_BIO_FILE);
                byte[] all;
                try (FileInputStream fis = new FileInputStream(f)) {
                    all = fis.readAllBytes();
                }
                if (all.length < 1 + 12 + 32 + 16) {
                    clearVaultBiometric();
                    onVaultBioResult(3, null, "");
                    return;
                }
                int ivLen = all[0] & 0xFF;
                byte[] iv = Arrays.copyOfRange(all, 1, 1 + ivLen);
                byte[] ct = Arrays.copyOfRange(all, 1 + ivLen, all.length);

                KeyStore ks = KeyStore.getInstance("AndroidKeyStore");
                ks.load(null);
                SecretKey sk = (SecretKey) ks.getKey(VAULT_BIO_ALIAS, null);
                if (sk == null) {
                    clearVaultBiometric();
                    onVaultBioResult(3, null, "");
                    return;
                }
                Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
                cipher.init(Cipher.DECRYPT_MODE, sk, new GCMParameterSpec(128, iv));

                BiometricPrompt prompt = new BiometricPrompt.Builder(this)
                        .setTitle("Unlock Private Vault")
                        .setSubtitle("Scan your fingerprint to decrypt files")
                        .setNegativeButton("Use Password", getMainExecutor(), (d, w) -> {
                            biometricPromptActive = false;
                            onVaultBioResult(3, null, "");
                        })
                        .build();
                biometricPromptActive = true;
                prompt.authenticate(new BiometricPrompt.CryptoObject(cipher), new CancellationSignal(),
                        getMainExecutor(), new BiometricPrompt.AuthenticationCallback() {
                            @Override
                            public void onAuthenticationSucceeded(BiometricPrompt.AuthenticationResult res) {
                                biometricPromptActive = false;
                                byte[] raw = null;
                                try {
                                    raw = res.getCryptoObject().getCipher().doFinal(ct);
                                    onVaultBioResult(2, raw, "");
                                } catch (Exception e) {
                                    onVaultBioResult(3, null, "Unlock with vault password");
                                } finally {
                                    if (raw != null) Arrays.fill(raw, (byte) 0);
                                }
                            }
                            @Override
                            public void onAuthenticationError(int code, CharSequence err) {
                                biometricPromptActive = false;
                                if (code == BiometricPrompt.BIOMETRIC_ERROR_USER_CANCELED
                                        || code == BiometricPrompt.BIOMETRIC_ERROR_CANCELED) {
                                    onVaultBioResult(0, null, "");
                                } else {
                                    onVaultBioResult(3, null, err != null ? err.toString() : "");
                                }
                            }
                        });
            } catch (KeyPermanentlyInvalidatedException e) {
                biometricPromptActive = false;
                clearVaultBiometric();
                onVaultBioResult(3, null, "Biometrics changed — enter vault password");
            } catch (Exception e) {
                biometricPromptActive = false;
                onVaultBioResult(3, null, "");
            }
        });
    }

    @Override
    public void onTrimMemory(int level) {
        super.onTrimMemory(level);
        onTrim(level);
        if (level >= TRIM_MEMORY_BACKGROUND) System.gc();
    }

    private static native void onText(String text, int selStart, int selEnd, int compStart, int compEnd);
    private static native void onAction();
    private static native void onTrim(int level);
    private static native void onInsets(int top, int bottom, int left, int right);
    private static native void onOAuthCallback(String uri);
    private static native void onBack();
    private static native void onVaultBioResult(int kind, byte[] key32, String msg);

    private static final class Bridge extends BaseInputConnection {
        private final Editable text;
        Bridge(View v, Editable text) { super(v, true); this.text = text; }
        @Override public Editable getEditable() { return text; }
        private boolean push(boolean r) {
            Editable e = getEditable();
            onText(e.toString(), Selection.getSelectionStart(e), Selection.getSelectionEnd(e),
                    getComposingSpanStart(e), getComposingSpanEnd(e));
            return r;
        }
        @Override public boolean commitText(CharSequence t, int p) { return push(super.commitText(t, p)); }
        @Override public boolean setComposingText(CharSequence t, int p) { return push(super.setComposingText(t, p)); }
        @Override public boolean finishComposingText() { return push(super.finishComposingText()); }
        @Override public boolean deleteSurroundingText(int b, int a) { return push(super.deleteSurroundingText(b, a)); }
        @Override public boolean setSelection(int s, int e) { return push(super.setSelection(s, e)); }
        @Override public boolean setComposingRegion(int s, int e) { return push(super.setComposingRegion(s, e)); }
        @Override public boolean deleteSurroundingTextInCodePoints(int b, int a) {
            return push(super.deleteSurroundingTextInCodePoints(b, a));
        }
        @Override public boolean replaceText(int start, int end, CharSequence t, int p, TextAttribute attr) {
            return push(super.replaceText(start, end, t, p, attr));
        }
        @Override public boolean endBatchEdit() { boolean more = super.endBatchEdit(); push(true); return more; }
        @Override public boolean performEditorAction(int action) { onAction(); return true; }
        @Override public boolean sendKeyEvent(KeyEvent k) {
            if (k.getAction() != KeyEvent.ACTION_DOWN) return true;
            Editable e = getEditable();
            int s = Selection.getSelectionStart(e), end = Selection.getSelectionEnd(e);
            switch (k.getKeyCode()) {
                case KeyEvent.KEYCODE_DEL:
                    if (s != end) { e.delete(Math.min(s, end), Math.max(s, end)); return push(true); }
                    return push(super.deleteSurroundingTextInCodePoints(1, 0));
                case KeyEvent.KEYCODE_ENTER: onAction(); return true;
                default:
                    int u = k.getUnicodeChar();
                    return u == 0 || commitText(new String(Character.toChars(u)), 1);
            }
        }
    }
}
