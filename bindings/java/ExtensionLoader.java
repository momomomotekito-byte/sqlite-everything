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
 * {@code sqlite_everything} 拡張を xerial sqlite-jdbc から扱うための小さなユーティリティ。
 *
 * <p>{@code sqlite_everything} は SQLite のロード可能拡張で、テキスト処理・暗号・
 * 日時・JSON・集計など多数の SQL 関数を追加する。ビルド成果物の名前は OS ごとに
 * 異なり、Windows では {@code sqlite_everything.dll}、Linux では
 * {@code libsqlite_everything.so}、macOS では {@code libsqlite_everything.dylib}
 * になる。このクラスは拡張の読み込みと、読み込み後に利用できる関数名の一覧取得
 * だけを担当する。
 *
 * <h2>使い方</h2>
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
 * <p>既存の接続を使う場合は、その接続が拡張ロードを許可している必要がある。
 * xerial では {@link SQLiteConfig#enableLoadExtension(boolean)} を設定して接続を
 * 作る（または JDBC URL に {@code enable_load_extension=true} を付ける）。
 *
 * <h2>既知の制限</h2>
 * <p>SQLite は {@code load_extension()} の実行中（アクティブな文がある間）に既存の
 * SQL 関数を再登録できない。{@code sqlite_everything} の full ビルドは SQLite
 * 組み込みの {@code sign()} を上書きするため、{@code load_extension()} SQL 関数
 * 経由の読み込みは {@code SQLITE_BUSY}（"unable to delete/modify user-function due
 * to active statements"）で失敗する。その場合は {@code math_extra} を除いた
 * ビルドを使うか、{@code sqlite3_load_extension()} C API を直接呼べるホストで
 * 読み込むこと。
 *
 * <p>このクラスは状態を持たないためスレッドセーフだが、引数として渡す
 * {@link Connection} 自体はスレッドセーフではない。
 *
 * @see <a href="https://sqlite.org/loadext.html">SQLite: Run-Time Loadable Extensions</a>
 * @see <a href="https://github.com/xerial/sqlite-jdbc">xerial sqlite-jdbc</a>
 */
public final class ExtensionLoader {

    /** 拡張ライブラリの基底名（Windows 以外では Cargo が {@code lib} を付ける）。 */
    private static final String LIBRARY_NAME = "sqlite_everything";

    private ExtensionLoader() {
        // ユーティリティクラスなのでインスタンス化しない。
    }

    /**
     * 拡張ライブラリを接続に読み込む。
     *
     * <p>{@code path} が拡張子（{@code .dll} / {@code .so} / {@code .dylib}）で
     * 終わっていない場合は、実行中の OS に応じた拡張子を補う。既存のディレクトリ
     * （または末尾がセパレータのパス）を渡した場合は、その中から OS に応じた既定の
     * ファイル名を探す。
     *
     * <p>接続は拡張ロードを許可している必要がある（{@link #connect(String, String)}
     * を使うか、xerial の {@link SQLiteConfig#enableLoadExtension(boolean)} を設定して
     * 開く）。SQLite の {@code load_extension()} を SQL 関数として実行するため、
     * パスは {@link PreparedStatement} でバインドする（パスにシングルクォートが
     * 含まれていても安全）。
     *
     * @param conn 対象の接続
     * @param path 拡張ライブラリのパス、またはそのディレクトリ
     * @throws SQLException 読み込みに失敗した場合。原因に応じたヒントを含む
     *     メッセージを持つ {@code SQLException} を投げる
     * @throws IllegalArgumentException {@code path} が空（または空白のみ）の場合
     * @throws NullPointerException 引数が {@code null} の場合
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
     * データベースを開き、同じ接続に拡張を読み込んで返す。
     *
     * <p>{@code db} はファイルパス、{@code :memory:}、または完全な JDBC URL
     * （{@code jdbc:sqlite:...}）を受け付ける。接続は
     * {@link SQLiteConfig#enableLoadExtension(boolean)} を有効にしてから作成する。
     * 呼び出し側が {@link Connection#close()} で閉じる責任を持つ。
     *
     * @param db データベースのパス、{@code :memory:}、または JDBC URL
     * @param path 拡張ライブラリのパス、またはそのディレクトリ
     * @return 拡張を読み込み済みの新しい接続
     * @throws SQLException 接続の作成または拡張の読み込みに失敗した場合
     * @throws IllegalArgumentException {@code path} が空（または空白のみ）の場合
     * @throws NullPointerException 引数が {@code null} の場合
     * @see #load(Connection, String)
     */
    public static Connection connect(String db, String path) throws SQLException {
        Objects.requireNonNull(db, "db は null にできません");

        SQLiteConfig config = new SQLiteConfig();
        // xerial sqlite-jdbc の実際の API 名は enableLoadExtension(boolean)。
        // なお SQLiteConfig#apply(Connection) はこの設定を適用しないため、
        // 必ず接続の生成時に設定する。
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
     * 接続で利用できるすべての SQL 関数名を返す。
     *
     * <p>{@code pragma_function_list} を参照するため SQLite 3.30 以降が必要。
     * 拡張が追加した関数だけでなく、SQLite 組み込みの関数も含む。重複しない
     * 名前を辞書順で返す。
     *
     * @param conn 対象の接続
     * @return 関数名の新しいリスト（呼び出し元が自由に変更できる）
     * @throws SQLException 一覧の取得に失敗した場合
     * @throws NullPointerException {@code conn} が {@code null} の場合
     */
    public static List<String> functions(Connection conn) throws SQLException {
        return functionNames(conn, false);
    }

    /**
     * 拡張（アプリケーション）が登録した SQL 関数名だけを返す。
     *
     * <p>{@code pragma_function_list} の {@code builtin = 0} を条件に使うので、
     * SQLite 組み込み関数は含まれない。{@code sqlite_everything} を読み込んだ
     * 接続では、拡張が提供する数百の関数名がここに含まれる（SQLite の
     * バージョンによっては FTS などの組み込みモジュールも {@code builtin = 0}
     * として現れる）。
     *
     * @param conn 対象の接続
     * @return 関数名の新しいリスト（呼び出し元が自由に変更できる）
     * @throws SQLException 一覧の取得に失敗した場合、または
     *     {@code builtin} 列を持たない古い SQLite の場合
     * @throws NullPointerException {@code conn} が {@code null} の場合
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
     * 拡張子が無ければ OS に応じた拡張子を補い、ディレクトリなら既定の
     * ライブラリ名を結合する。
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

    /** OS に応じた拡張子を返す。 */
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

    /** OS に応じた既定のライブラリファイル名を返す。 */
    private static String libraryFileName() {
        String os = osName();
        if (os.contains("win")) {
            return LIBRARY_NAME + ".dll";
        }
        // Cargo は Unix 系の cdylib に lib プレフィックスを付ける。
        String suffix = os.contains("mac") || os.contains("darwin") ? ".dylib" : ".so";
        return "lib" + LIBRARY_NAME + suffix;
    }

    private static String osName() {
        return System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
    }

    /**
     * 代表的な失敗に、原因と対処のヒントを付ける。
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
