// sqlite-everything ローダブル SQLite 拡張の .NET バインディング。
//
// sqlite-everything は一般的な SQLite ローダブル拡張で "sqlite3_extension_init" を
// エクスポートするため、Microsoft.Data.Sqlite の SqliteConnection.LoadExtension()
// でそのまま読み込める。P/Invoke のコードは不要。

#nullable enable

using System;
using System.Collections.Generic;
using System.Data;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Data.Sqlite;

namespace SqliteExtensions;

/// <summary>
/// <c>sqlite-everything</c> SQLite 拡張を <see cref="SqliteConnection"/> へ
/// 読み込むためのヘルパーです。
/// </summary>
/// <remarks>
/// <para>
/// ネイティブライブラリは Rust の cdylib <c>sqlite_everything</c> です:
/// Windows では <c>sqlite_everything.dll</c>、Linux では
/// <c>libsqlite_everything.so</c>、macOS では <c>libsqlite_everything.dylib</c>。
/// <c>sqlite3_extension_init</c> をエクスポートしているため、エントリポイント名を
/// 明示しなくても SQLite が見つけられます。
/// </para>
/// <para>典型的な使い方:</para>
/// <code>
/// using var db = SqliteEverything.Connect(":memory:");
/// using var cmd = db.CreateCommand();
/// cmd.CommandText = "select slugify('Hello, World!')";
/// Console.WriteLine(cmd.ExecuteScalar()); // hello-world
/// </code>
/// </remarks>
public static class SqliteEverything
{
    /// <summary>
    /// プラットフォーム固有の接頭辞と拡張子を除いた、ネイティブ拡張ライブラリの
    /// ベース名です。
    /// </summary>
    public const string LibraryName = "sqlite_everything";

    /// <summary>
    /// 明示的なパスが渡されないときに <see cref="Load"/> と <see cref="Connect"/> が
    /// 参照する、既定の拡張パスを上書きする環境変数の名前です。
    /// </summary>
    public const string PathEnvironmentVariable = "SQLITE_EVERYTHING_PATH";

    /// <summary>
    /// Python / Node バインディングと共通の環境変数の名前です。
    /// <see cref="PathEnvironmentVariable"/> が未設定のときに参照されます。
    /// </summary>
    public const string SharedPathEnvironmentVariable = "SQLEXT_LIB";

    /// <summary>
    /// 現在のオペレーティングシステムに対応するネイティブ拡張のファイル名を
    /// 取得します: Windows は <c>sqlite_everything.dll</c>、Linux (ELF) は
    /// <c>libsqlite_everything.so</c>、macOS は <c>libsqlite_everything.dylib</c>。
    /// </summary>
    public static string ExtensionFileName
    {
        get
        {
            var prefix = RuntimeInformation.IsOSPlatform(OSPlatform.Windows) ? string.Empty : "lib";
            return prefix + LibraryName + PlatformExtension;
        }
    }

    /// <summary>
    /// 開いている <see cref="SqliteConnection"/> に sqlite-everything 拡張を
    /// 読み込みます。
    /// </summary>
    /// <param name="conn">拡張を読み込む接続。開いている必要があります。</param>
    /// <param name="path">
    /// ネイティブ拡張へのパス（ライブラリ本体、またはそれを含むディレクトリ）。
    /// <see langword="null"/> または空の場合、<see cref="PathEnvironmentVariable"/>、
    /// <see cref="SharedPathEnvironmentVariable"/> の順に参照し、次にアプリケーションの
    /// ベースディレクトリ、バインディングアセンブリのディレクトリ、カレントディレクトリから
    /// <see cref="ExtensionFileName"/> を探索します。見つからない場合はファイル名のみを
    /// プラットフォームのローダーへ渡し、ローダー既定の検索パス（Windows は <c>PATH</c>、
    /// Linux は <c>LD_LIBRARY_PATH</c> とシステムディレクトリ、macOS は
    /// <c>DYLD_LIBRARY_PATH</c>）に任せます。
    /// </param>
    /// <exception cref="ArgumentNullException"><paramref name="conn"/> が <see langword="null"/> の場合。</exception>
    /// <exception cref="InvalidOperationException"><paramref name="conn"/> が開かれていない場合。</exception>
    /// <exception cref="SqliteException">ネイティブライブラリの読み込みまたは初期化に失敗した場合。</exception>
    public static void Load(SqliteConnection conn, string? path = null)
    {
        ArgumentNullException.ThrowIfNull(conn);
        EnsureOpen(conn);

        conn.LoadExtension(ResolvePath(path));
    }

    /// <summary>
    /// <paramref name="database"/> への新しい接続を開き、sqlite-everything 拡張を
    /// 読み込んで返します。
    /// </summary>
    /// <param name="database">データソース。データベースファイルのパスまたは <c>:memory:</c>。</param>
    /// <param name="path">ネイティブ拡張へのパス。解決規則は <see cref="Load"/> を参照してください。</param>
    /// <returns>
    /// 拡張を読み込み済みの、開いた <see cref="SqliteConnection"/>。接続の所有権は
    /// 呼び出し側にあり、<c>using</c> 宣言などで破棄してください。
    /// </returns>
    /// <exception cref="ArgumentNullException"><paramref name="database"/> が <see langword="null"/> の場合。</exception>
    /// <exception cref="SqliteException">
    /// データベースを開けなかった場合、またはネイティブ拡張を読み込めなかった場合。
    /// </exception>
    public static SqliteConnection Connect(string database, string? path = null)
    {
        ArgumentNullException.ThrowIfNull(database);

        var connectionString = new SqliteConnectionStringBuilder
        {
            DataSource = database,
        }.ToString();

        var conn = new SqliteConnection(connectionString);
        try
        {
            conn.Open();
            Load(conn, path);
            return conn;
        }
        catch
        {
            conn.Dispose();
            throw;
        }
    }

    /// <summary>
    /// <paramref name="conn"/> に登録されている SQL 関数のうち、SQLite 組み込みでは
    /// ない関数名を列挙します。つまり sqlite-everything などの読み込み済み拡張が提供する
    /// 関数（およびアプリケーションが定義した関数）です。
    /// </summary>
    /// <param name="conn">調べる接続。開いている必要があります。</param>
    /// <returns>
    /// 重複を除いた関数名を、大文字小文字を区別しない昇順で返します。スカラー関数・
    /// 集約関数・ウィンドウ関数をすべて含み、引数の個数違いのシグネチャは1つにまとめられます。
    /// </returns>
    /// <remarks>
    /// <c>PRAGMA function_list</c> を使用します（<c>SQLITE_OMIT_INTROSPECTION_PRAGMAS</c> を
    /// 定義せずにビルドされた SQLite）。関数を登録する拡張が1つも読み込まれていない場合、
    /// 一覧は空になります。仮想テーブルモジュールと照合順序は関数ではないため含まれません。
    /// </remarks>
    /// <exception cref="ArgumentNullException"><paramref name="conn"/> が <see langword="null"/> の場合。</exception>
    /// <exception cref="InvalidOperationException"><paramref name="conn"/> が開かれていない場合。</exception>
    /// <exception cref="NotSupportedException">SQLite ライブラリが <c>PRAGMA function_list</c> に対応していない場合。</exception>
    public static IReadOnlyList<string> Functions(SqliteConnection conn)
    {
        ArgumentNullException.ThrowIfNull(conn);
        EnsureOpen(conn);

        using var command = conn.CreateCommand();
        command.CommandText =
            "SELECT DISTINCT name FROM pragma_function_list WHERE builtin = 0 AND name IS NOT NULL ORDER BY name COLLATE NOCASE";

        var names = new List<string>();
        try
        {
            using var reader = command.ExecuteReader();
            while (reader.Read())
            {
                names.Add(reader.GetString(0));
            }
        }
        catch (SqliteException ex)
        {
            throw new NotSupportedException(
                "関数一覧の取得には、内部情報用プラグマを有効にしてビルドされた SQLite (PRAGMA function_list) が必要です。",
                ex);
        }

        return names;
    }

    private static string PlatformExtension
    {
        get
        {
            if (RuntimeInformation.IsOSPlatform(OSPlatform.Windows))
            {
                return ".dll";
            }

            if (RuntimeInformation.IsOSPlatform(OSPlatform.OSX))
            {
                return ".dylib";
            }

            return ".so";
        }
    }

    private static void EnsureOpen(SqliteConnection conn)
    {
        if (conn.State != ConnectionState.Open)
        {
            throw new InvalidOperationException(
                "拡張を使用する前に接続を開いてください。先に Open() を呼ぶか、" +
                "接続を開いてくれる SqliteEverything.Connect(...) を使用してください。");
        }
    }

    private static string ResolvePath(string? path)
    {
        if (!string.IsNullOrWhiteSpace(path))
        {
            return NormalizePath(path);
        }

        var configured = Environment.GetEnvironmentVariable(PathEnvironmentVariable)
            ?? Environment.GetEnvironmentVariable(SharedPathEnvironmentVariable);
        if (!string.IsNullOrWhiteSpace(configured))
        {
            return NormalizePath(configured);
        }

        foreach (var directory in DefaultSearchDirectories())
        {
            foreach (var fileName in CandidateFileNames())
            {
                var candidate = Path.Combine(directory, fileName);
                if (File.Exists(candidate))
                {
                    return candidate;
                }
            }
        }

        // ローカルに見つからない場合は、OS のローダーに PATH / LD_LIBRARY_PATH の
        // 探索を任せる。
        return ExtensionFileName;
    }

    private static string NormalizePath(string path)
    {
        if (Directory.Exists(path))
        {
            return Path.Combine(path, ExtensionFileName);
        }

        return Path.GetExtension(path).Length == 0 ? path + PlatformExtension : path;
    }

    private static IEnumerable<string> DefaultSearchDirectories()
    {
        yield return AppContext.BaseDirectory;

        var assemblyLocation = typeof(SqliteEverything).Assembly.Location;
        if (!string.IsNullOrEmpty(assemblyLocation))
        {
            var assemblyDirectory = Path.GetDirectoryName(assemblyLocation);
            if (!string.IsNullOrEmpty(assemblyDirectory))
            {
                yield return assemblyDirectory;
            }
        }

        yield return Directory.GetCurrentDirectory();
    }

    private static IEnumerable<string> CandidateFileNames()
    {
        yield return ExtensionFileName;

        // "lib" 接頭辞の有無という、もう一方の一般的な命名にも対応する。
        yield return ExtensionFileName.StartsWith("lib", StringComparison.Ordinal)
            ? ExtensionFileName.Substring("lib".Length)
            : "lib" + ExtensionFileName;
    }
}
