package dev.filesrs.app;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.database.Cursor;
import android.database.MatrixCursor;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.provider.OpenableColumns;
import android.webkit.MimeTypeMap;

import java.io.File;
import java.io.FileNotFoundException;
import java.io.IOException;

/** Zero-dependency ContentProvider to open/share local files and stream encrypted vault entries safely on Android 7+. */
public final class LocalFileProvider extends ContentProvider {
    public static final String AUTHORITY = "dev.filesrs.app.provider";

    public static Uri uriForFile(File file) {
        String abs = file.getAbsolutePath();
        while (abs.startsWith("/")) abs = abs.substring(1);
        return new Uri.Builder()
                .scheme("content")
                .authority(AUTHORITY)
                .appendEncodedPath(Uri.encode(abs, "/"))
                .build();
    }

    public static Uri uriForVault(String vaultId, String fileName) {
        return new Uri.Builder()
                .scheme("content")
                .authority(AUTHORITY)
                .appendPath("vault")
                .appendPath(vaultId)
                .appendPath(fileName)
                .build();
    }

    private static String[] parseVaultPath(Uri uri) {
        String p = uri.getPath();
        if (p == null || !p.startsWith("/vault/")) return null;
        String rest = p.substring("/vault/".length());
        int slash = rest.indexOf('/');
        if (slash <= 0 || slash + 1 >= rest.length()) return null;
        return new String[] { rest.substring(0, slash), rest.substring(slash + 1) };
    }

    private File resolve(Uri uri) throws FileNotFoundException {
        String p = uri.getPath();
        if (p == null || p.isEmpty()) throw new FileNotFoundException("Empty path");
        File f = new File(p);
        if (!f.exists() || !f.isFile()) throw new FileNotFoundException(p);
        return f;
    }

    @Override public boolean onCreate() { return true; }

    @Override
    public Cursor query(Uri uri, String[] projection, String selection, String[] selectionArgs, String sortOrder) {
        String[] vp = parseVaultPath(uri);
        if (vp != null) {
            long sz = nativeVaultEntrySize(vp[0]);
            if (sz < 0) return null;
            String[] cols = projection != null ? projection : new String[] { OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE };
            MatrixCursor c = new MatrixCursor(cols, 1);
            Object[] row = new Object[cols.length];
            for (int i = 0; i < cols.length; i++) {
                if (OpenableColumns.DISPLAY_NAME.equals(cols[i])) row[i] = vp[1];
                else if (OpenableColumns.SIZE.equals(cols[i])) row[i] = sz;
            }
            c.addRow(row);
            return c;
        }
        File f;
        try { f = resolve(uri); } catch (FileNotFoundException e) { return null; }
        String[] cols = projection != null ? projection : new String[] { OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE };
        MatrixCursor c = new MatrixCursor(cols, 1);
        Object[] row = new Object[cols.length];
        for (int i = 0; i < cols.length; i++) {
            if (OpenableColumns.DISPLAY_NAME.equals(cols[i])) row[i] = f.getName();
            else if (OpenableColumns.SIZE.equals(cols[i])) row[i] = f.length();
        }
        c.addRow(row);
        return c;
    }

    @Override
    public String getType(Uri uri) {
        String path = uri.getPath();
        if (path == null) return "application/octet-stream";
        int dot = path.lastIndexOf('.');
        if (dot >= 0 && dot + 1 < path.length()) {
            String ext = path.substring(dot + 1).toLowerCase();
            String mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext);
            if (mime != null) return mime;
        }
        return "application/octet-stream";
    }

    @Override
    public ParcelFileDescriptor openFile(Uri uri, String mode) throws FileNotFoundException {
        String[] vp = parseVaultPath(uri);
        if (vp != null) {
            final String id = vp[0];
            if (nativeVaultEntrySize(id) < 0) {
                throw new FileNotFoundException("Vault locked or entry missing");
            }
            try {
                ParcelFileDescriptor[] pipe = ParcelFileDescriptor.createPipe();
                final int writeFd = pipe[1].detachFd();
                Thread t = new Thread(() -> nativeStreamVaultToFd(id, writeFd), "vault-pipe");
                t.start();
                return pipe[0];
            } catch (IOException e) {
                throw new FileNotFoundException("Pipe failed: " + e.getMessage());
            }
        }
        File f = resolve(uri);
        int flags = mode != null && mode.contains("w")
                ? ParcelFileDescriptor.MODE_READ_WRITE
                : ParcelFileDescriptor.MODE_READ_ONLY;
        return ParcelFileDescriptor.open(f, flags);
    }

    private static native long nativeVaultEntrySize(String id);
    private static native void nativeStreamVaultToFd(String id, int writeFd);

    @Override public Uri insert(Uri uri, ContentValues values) { return null; }
    @Override public int delete(Uri uri, String selection, String[] selectionArgs) { return 0; }
    @Override public int update(Uri uri, ContentValues values, String selection, String[] selectionArgs) { return 0; }
}
