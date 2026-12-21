package io.github.yerayl.lanshare;

import java.io.IOException;
import java.io.InputStream;
import java.io.PushbackInputStream;
import java.net.ProtocolException;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

import static java.nio.charset.StandardCharsets.UTF_8;

/**
 * Sequential multipart reader. A part reports EOF only after a complete boundary;
 * EOF on the underlying socket during a file makes storage roll back the upload.
 */
final class Multipart extends InputStream {
    private final PushbackInputStream source;
    private final byte[] delimiter;
    private final byte[] buffer = new byte[64 * 1024];
    private int position, limit;
    private boolean partDone = true, last;
    String field, filename;

    Multipart(InputStream body, String contentType) throws IOException {
        String boundary = parameter(contentType, "boundary");
        if (boundary == null || !boundary.matches("[ -~]{1,70}")
                || !"multipart/form-data".equalsIgnoreCase(contentType.split(";", 2)[0].trim())) {
            throw new ProtocolException();
        }
        source = new PushbackInputStream(body, buffer.length);
        delimiter = ("\r\n--" + boundary).getBytes(UTF_8);
        if (!HttpExchange.line(source, 128).equals("--" + boundary)) throw new ProtocolException();
    }

    private static String parameter(String value, String key) {
        if (value == null) return null;
        Matcher params = Pattern.compile(";\\s*([^=; ]+)\\s*=\\s*(?:\"([^\"]*)\"|([^;]*))").matcher(value);
        while (params.find()) {
            if (key.equalsIgnoreCase(params.group(1))) {
                return params.group(2) != null ? params.group(2) : params.group(3).trim();
            }
        }
        return null;
    }

    boolean next() throws IOException {
        // A rejected part or failed storage write can leave unread bytes.
        while (position < limit || !partDone) {
            position = limit;
            if (!partDone) fill();
        }
        if (last) {
            while (source.read(buffer) != -1) { /* consume optional epilogue */ }
            return false;
        }
        String disposition = HttpExchange.headers(source).get("content-disposition");
        field = parameter(disposition, "name");
        filename = parameter(disposition, "filename");
        partDone = false;
        return true;
    }

    private void fill() throws IOException {
        position = 0;
        int markerLength = delimiter.length + 2;
        limit = source.read(buffer, 0, buffer.length - markerLength);
        if (limit < 0) throw new ProtocolException();
        for (int i = 0; i < limit; i++) {
            if (buffer[i] != '\r') continue;
            // A marker can straddle any number of TCP packets. Read ahead only
            // when a candidate touches the end, then include the two suffix bytes.
            if (limit - i < markerLength) {
                if (i > 0) {
                    source.unread(buffer, i, limit - i);
                    limit = i;
                    return;
                }
                while (limit < markerLength) {
                    int n = source.read(buffer, limit, markerLength - limit);
                    if (n == -1) throw new ProtocolException();
                    limit += n;
                }
            }
            int j = 1;
            while (j < delimiter.length && buffer[i + j] == delimiter[j]) j++;
            if (j < delimiter.length) continue;
            byte a = buffer[i + j], b = buffer[i + j + 1];
            if (a == '-' && b == '-') last = true;
            else if (a != '\r' || b != '\n') continue;
            source.unread(buffer, i + markerLength, limit - i - markerLength);
            limit = i;
            partDone = true;
            return;
        }
    }

    private boolean availablePart() throws IOException {
        if (position >= limit && !partDone) fill();
        return position < limit;
    }

    @Override public int read() throws IOException {
        return availablePart() ? buffer[position++] & 255 : -1;
    }

    @Override public int read(byte[] b, int off, int len) throws IOException {
        if (len == 0) return 0;
        if (!availablePart()) return -1;
        int count = Math.min(limit - position, len);
        System.arraycopy(buffer, position, b, off, count);
        position += count;
        return count;
    }
}
