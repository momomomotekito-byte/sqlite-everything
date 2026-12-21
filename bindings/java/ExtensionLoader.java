import java.io.File;
import java.sql.Connection;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.sql.Statement;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.Objects;

import org.sqlite.SQLiteConfig;

/**
 * Small utility for using the {@code sqlite_everything} extension from xerial sqlite-jdbc.
 *
 * <p>{@code sqlite_everything} is a loadable SQLite extension that adds many SQL
 * functions for text processing, cryptography, date/time, JSON, aggregation, and more.
 * The build artifact name differs per OS: {@code sqlite_everything.dll} on Windows,
 * {@code libsqlite_everything.so} on Linux, and {@code libsqlite_everything.dylib} on
 * macOS. This class is only responsible for loading the extension and listing the
 * function names available after loading.
 *
 * <h2>Usage</h2>
 * <pre>{@code
 * try (Connection conn = ExtensionLoader.connect(":memory:", "target/release/sqlite_everything")) {
 *     try (Statement st = conn.createStatement();
 *          ResultSet rs = st.executeQuery("select slugify('Hello, World!')")) {
 *         rs.next();
 *         System.out.println(rs.getString(1)); // hello-world
 *     }
 * }
 * }</pre>
 *
 * <p>When using an existing connection, that connection must allow extension loading.
 * With xerial, create the connection with {@link SQLiteConfig#enableLoadExtension(boolean)}
 * set (or add {@code enable_load_extension=true} to the JDBC URL).
 *
 * <h2>Known limitations</h2>
 * <p>SQLite cannot re-register an existing SQL function while {@code load_extension()}
 * is running (while there are active statements). The full build of
 * {@code sqlite_everything} overrides SQLite's built-in {@code sign()}, so loading via
 * the {@code load_extension()} SQL function fails with {@code SQLITE_BUSY} ("unable to
 * delete/modify user-function due to active statements"). In that case use a build
 * without {@code math_extra}, or load it in a host that can call the
 * {@code sqlite3_load_extension()} C API directly.
 *
 * <p>This class holds no state and is therefore thread-safe, but the
 * {@link Connection} passed as an argument is not thread-safe itself.
 *
 * @see <a href="https://sqlite.org/loadext.html">SQLite: Run-Time Loadable Extensions</a>
 * @see <a href="https://github.com/xerial/sqlite-jdbc">xerial sqlite-jdbc</a>
 */
public final class ExtensionLoader {

    /** Base name of the extension library (Cargo adds {@code lib} on non-Windows platforms). */
    private static final String LIBRARY_NAME = "sqlite_everything";

    private ExtensionLoader() {
        // Utility class; do not instantiate.
    }

    /**
     * Load the extension library into a connection.
     *
     * <p>If {@code path} does not end with an extension ({@code .dll} / {@code .so} /
     * {@code .dylib}), the extension for the running OS is appended. If an existing
     * directory (or a path ending with a separator) is passed, the default file name
     * for the OS is searched for inside it.
     *
     * <p>The connection must allow extension loading (use
     * {@link #connect(String, String)}, or open it with xerial's
     * {@link SQLiteConfig#enableLoadExtension(boolean)} set). Because this runs
     * SQLite's {@code load_extension()} as a SQL function, the path is bound with a
     * {@link PreparedStatement} (safe even if the path contains single quotes).
     *
     * @param conn the target connection
     * @param path the path of the extension library, or its directory
     * @throws SQLException if loading fails. Throws a {@code SQLException} whose
     *     message includes a hint depending on the cause
     * @throws IllegalArgumentException if {@code path} is empty (or only whitespace)
     * @throws NullPointerException if an argument is {@code null}
     */
    public static void load(Connection conn, String path) throws SQLException {
        Objects.requireNonNull(conn, "conn は null にできません");
        Objects.requireNonNull(path, "path は null にできません");

        String location = resolveLibraryPath(path);
        try (PreparedStatement stmt = conn.prepareStatement("select load_extension(?)")) {
            stmt.setString(1, location);
            stmt.execute();
        } catch (SQLException e) {
            throw describeFailure(location, e);
        }
    }

    /**
     * Open a database, load the extension into the same connection, and return it.
     *
     * <p>{@code db} accepts a file path, {@code :memory:}, or a full JDBC URL
     * ({@code jdbc:sqlite:...}). The connection is created after enabling
     * {@link SQLiteConfig#enableLoadExtension(boolean)}. The caller is responsible
     * for closing it with {@link Connection#close()}.
     *
     * @param db the database path, {@code :memory:}, or a JDBC URL
     * @param path the path of the extension library, or its directory
     * @return a new connection with the extension loaded
     * @throws SQLException if creating the connection or loading the extension fails
     * @throws IllegalArgumentException if {@code path} is empty (or only whitespace)
     * @throws NullPointerException if an argument is {@code null}
     * @see #load(Connection, String)
     */
    public static Connection connect(String db, String path) throws SQLException {
        Objects.requireNonNull(db, "db は null にできません");

        SQLiteConfig config = new SQLiteConfig();
        // The actual xerial sqlite-jdbc API name is enableLoadExtension(boolean).
        // Note that SQLiteConfig#apply(Connection) does not apply this setting,
        // so it must be set when the connection is created.
        config.enableLoadExtension(true);

        String url = db.startsWith("jdbc:sqlite:") ? db : "jdbc:sqlite:" + db;
        Connection conn = config.createConnection(url);
        try {
            load(conn, path);
            return conn;
        } catch (SQLException | RuntimeException e) {
            try {
                conn.close();
            } catch (SQLException closeError) {
                e.addSuppressed(closeError);
            }
            throw e;
        }
    }

    /**
     * Return all SQL function names available on the connection.
     *
     * <p>Requires SQLite 3.30 or later because it reads {@code pragma_function_list}.
     * Includes SQLite built-in functions as well as those added by the extension.
     * Returns unique names in lexicographic order.
     *
     * @param conn the target connection
     * @return a new list of function names (the caller may modify it freely)
     * @throws SQLException if the list cannot be retrieved
     * @throws NullPointerException if {@code conn} is {@code null}
     */
    public static List<String> functions(Connection conn) throws SQLException {
        return functionNames(conn, false);
    }

    /**
     * Return only the SQL function names registered by the extension (or application).
     *
     * <p>Because it filters on {@code builtin = 0} in {@code pragma_function_list},
     * SQLite built-in functions are excluded. On a connection that loaded
     * {@code sqlite_everything}, this includes the hundreds of function names the
     * extension provides (depending on the SQLite version, built-in modules such as
     * FTS may also appear as {@code builtin = 0}).
     *
     * @param conn the target connection
     * @return a new list of function names (the caller may modify it freely)
     * @throws SQLException if the list cannot be retrieved, or on an older SQLite
     *     without a {@code builtin} column
     * @throws NullPointerException if {@code conn} is {@code null}
     */
    public static List<String> extensionFunctions(Connection conn) throws SQLException {
        return functionNames(conn, true);
    }

    private static List<String> functionNames(Connection conn, boolean extensionOnly)
            throws SQLException {
        Objects.requireNonNull(conn, "conn は null にできません");

        String sql = extensionOnly
                ? "select distinct name from pragma_function_list where builtin = 0 order by name"
                : "select distinct name from pragma_function_list order by name";

        List<String> names = new ArrayList<>();
        try (Statement stmt = conn.createStatement();
                ResultSet rs = stmt.executeQuery(sql)) {
            while (rs.next()) {
                names.add(rs.getString(1));
            }
        }
        return names;
    }

    /**
     * Append the OS-specific extension if there is none, and join the default
     * library name if the path is a directory.
     */
    private static String resolveLibraryPath(String path) {
        String candidate = path.trim();
        if (candidate.isEmpty()) {
            throw new IllegalArgumentException("path が空です");
        }

        String lower = candidate.toLowerCase(Locale.ROOT);
        if (lower.endsWith(".dll") || lower.endsWith(".so") || lower.endsWith(".dylib")) {
            return candidate;
        }

        File file = new File(candidate);
        boolean directory = file.isDirectory()
                || candidate.endsWith("/")
                || candidate.endsWith("\\");
        if (directory) {
            return new File(file, libraryFileName()).getPath();
        }
        return candidate + nativeExtension();
    }

    /** Return the extension for the OS. */
    private static String nativeExtension() {
        String os = osName();
        if (os.contains("win")) {
            return ".dll";
        }
        if (os.contains("mac") || os.contains("darwin")) {
            return ".dylib";
        }
        return ".so";
    }

    /** Return the default library file name for the OS. */
    private static String libraryFileName() {
        String os = osName();
        if (os.contains("win")) {
            return LIBRARY_NAME + ".dll";
        }
        // Cargo adds the lib prefix to Unix cdylibs.
        String suffix = os.contains("mac") || os.contains("darwin") ? ".dylib" : ".so";
        return "lib" + LIBRARY_NAME + suffix;
    }

    private static String osName() {
        return System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
    }

    /**
     * Attach a cause and remediation hint to common failures.
     */
    private static SQLException describeFailure(String location, SQLException cause) {
        String message = cause.getMessage() == null ? "" : cause.getMessage();
        String hint = null;

        if (message.contains("unable to delete/modify user-function")) {
            hint = "SQLite は load_extension() の実行中（アクティブな文がある間）に既存の関数を"
                    + "再登録できません。sqlite_everything の full ビルドは組み込みの sign() を"
                    + "上書きするため、この経路では読み込めません。math_extra を外したビルドを"
                    + "使うか、sqlite3_load_extension() C API を直接呼べるホストで読み込んでください。";
        } else if (message.contains("not authorized")) {
            hint = "接続が拡張ロードを許可していません。SQLiteConfig.enableLoadExtension(true) で"
                    + "開いた接続（または ExtensionLoader.connect()）を使ってください。";
        } else if (message.contains("The specified module could not be found")
                || message.contains("cannot open shared object file")
                || message.contains("image not found")) {
            hint = "拡張ファイルが見つかりません。パスと OS ごとの拡張子"
                    + "（Windows: .dll / macOS: .dylib / その他: .so）を確認してください。";
        }

        if (hint == null) {
            return cause;
        }
        return new SQLException(hint + " [path=" + location + "]",
                cause.getSQLState(), cause.getErrorCode(), cause);
    }
}
