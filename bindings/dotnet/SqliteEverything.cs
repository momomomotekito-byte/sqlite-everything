// .NET bindings for the sqlite-everything loadable SQLite extension.
//
// sqlite-everything is a regular SQLite loadable extension that exports
// "sqlite3_extension_init", so it can be loaded directly with
// Microsoft.Data.Sqlite's SqliteConnection.LoadExtension(). No P/Invoke code
// is needed.

#nullable enable

using System;
using System.Collections.Generic;
using System.Data;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Data.Sqlite;

namespace SqliteExtensions;

/// <summary>
/// Helpers for loading the <c>sqlite-everything</c> SQLite extension into a
/// <see cref="SqliteConnection"/>.
/// </summary>
/// <remarks>
/// <para>
/// The native library is the Rust cdylib <c>sqlite_everything</c>:
/// <c>sqlite_everything.dll</c> on Windows, <c>libsqlite_everything.so</c> on
/// Linux, and <c>libsqlite_everything.dylib</c> on macOS. Because it exports
/// <c>sqlite3_extension_init</c>, SQLite can find it without an explicit entry
/// point name.
/// </para>
/// <para>Typical usage:</para>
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
    /// Base name of the native extension library, without the platform-specific
    /// prefix and extension.
    /// </summary>
    public const string LibraryName = "sqlite_everything";

    /// <summary>
    /// Name of the environment variable that overrides the default extension
    /// path used by <see cref="Load"/> and <see cref="Connect"/> when no
    /// explicit path is given.
    /// </summary>
    public const string PathEnvironmentVariable = "SQLITE_EVERYTHING_PATH";

    /// <summary>
    /// Name of the environment variable shared with the Python / Node
    /// bindings. Referenced when <see cref="PathEnvironmentVariable"/> is not set.
    /// </summary>
    public const string SharedPathEnvironmentVariable = "SQLEXT_LIB";

    /// <summary>
    /// Gets the file name of the native extension for the current operating
    /// system: <c>sqlite_everything.dll</c> on Windows, <c>libsqlite_everything.so</c>
    /// on Linux (ELF), and <c>libsqlite_everything.dylib</c> on macOS.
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
    /// Loads the sqlite-everything extension into an open
    /// <see cref="SqliteConnection"/>.
    /// </summary>
    /// <param name="conn">Connection to load the extension into. Must be open.</param>
    /// <param name="path">
    /// Path to the native extension (the library itself, or a directory containing it).
    /// When <see langword="null"/> or empty, <see cref="PathEnvironmentVariable"/>
    /// and then <see cref="SharedPathEnvironmentVariable"/> are consulted; next,
    /// <see cref="ExtensionFileName"/> is searched in the application base
    /// directory, the binding assembly directory, and the current directory.
    /// If not found, only the file name is passed to the platform loader and
    /// its default search path is used (Windows: <c>PATH</c>; Linux:
    /// <c>LD_LIBRARY_PATH</c> and system directories; macOS:
    /// <c>DYLD_LIBRARY_PATH</c>).
    /// </param>
    /// <exception cref="ArgumentNullException">If <paramref name="conn"/> is <see langword="null"/>.</exception>
    /// <exception cref="InvalidOperationException">If <paramref name="conn"/> is not open.</exception>
    /// <exception cref="SqliteException">If loading or initializing the native library fails.</exception>
    public static void Load(SqliteConnection conn, string? path = null)
    {
        ArgumentNullException.ThrowIfNull(conn);
        EnsureOpen(conn);

        conn.LoadExtension(ResolvePath(path));
    }

    /// <summary>
    /// Opens a new connection to <paramref name="database"/>, loads the
    /// sqlite-everything extension, and returns it.
    /// </summary>
    /// <param name="database">Data source. A database file path or <c>:memory:</c>.</param>
    /// <param name="path">Path to the native extension. See <see cref="Load"/> for the resolution rules.</param>
    /// <returns>
    /// The open <see cref="SqliteConnection"/> with the extension loaded. The
    /// caller owns the connection and should dispose it, for example with a
    /// <c>using</c> declaration.
    /// </returns>
    /// <exception cref="ArgumentNullException">If <paramref name="database"/> is <see langword="null"/>.</exception>
    /// <exception cref="SqliteException">
    /// If the database cannot be opened, or the native extension cannot be loaded.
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
    /// Lists the names of SQL functions registered on <paramref name="conn"/>
    /// that are not SQLite built-ins, i.e. functions provided by loaded
    /// extensions such as sqlite-everything (and functions defined by the
    /// application).
    /// </summary>
    /// <param name="conn">Connection to inspect. Must be open.</param>
    /// <returns>
    /// Deduplicated function names in case-insensitive ascending order.
    /// Includes scalar, aggregate, and window functions; signatures that
    /// differ only in argument count are merged into one.
    /// </returns>
    /// <remarks>
    /// Uses <c>PRAGMA function_list</c> (SQLite built without
    /// <c>SQLITE_OMIT_INTROSPECTION_PRAGMAS</c>). If no extension that
    /// registers functions is loaded, the list is empty. Virtual table
    /// modules and collations are not functions and are therefore excluded.
    /// </remarks>
    /// <exception cref="ArgumentNullException">If <paramref name="conn"/> is <see langword="null"/>.</exception>
    /// <exception cref="InvalidOperationException">If <paramref name="conn"/> is not open.</exception>
    /// <exception cref="NotSupportedException">If the SQLite library does not support <c>PRAGMA function_list</c>.</exception>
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

        // If not found locally, let the OS loader search
        // PATH / LD_LIBRARY_PATH.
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

        // Also support the other common naming convention: with or without
        // the "lib" prefix.
        yield return ExtensionFileName.StartsWith("lib", StringComparison.Ordinal)
            ? ExtensionFileName.Substring("lib".Length)
            : "lib" + ExtensionFileName;
    }
}
