// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

// Independent client for mssql-mock-tds/tests/sqlclient_reference.rs: reads the
// fixtures that test registers and prints one line per scenario for it to compare.

using System.Globalization;
using System.Text;
using Microsoft.Data.SqlClient;

if (args.Length is < 1 or > 2 || !int.TryParse(args[0], out var port)
    || (args.Length == 2 && args[1] != "tls"))
{
    Console.Error.WriteLine("usage: SqlClientReference <mock-port> [tls]");
    return 2;
}
var tls = args.Length == 2;

// Managed networking is SqlClient's own TDS/SMP implementation and its only one
// on Linux and macOS; selecting it on Windows keeps the check the same everywhere.
AppContext.SetSwitch("Switch.Microsoft.Data.SqlClient.UseManagedNetworkingOnWindows", true);

// Writing UTF-8 directly leaves the code page of a shared console untouched.
using var output = new StreamWriter(Console.OpenStandardOutput(), new UTF8Encoding(false))
{
    AutoFlush = true,
};

using (var connection = Open(port, tls, mars: false))
{
    output.WriteLine($"plain: {Read(connection, "SELECT A")}");
    output.WriteLine($"types: {Read(connection, "SELECT TYPES")}");
    try
    {
        output.WriteLine($"error: none {Read(connection, "SELECT ERR")}");
    }
    catch (SqlException e)
    {
        output.WriteLine($"error: {e.Number} {e.Class} {e.State} {e.LineNumber} {e.Message}");
    }
    output.WriteLine($"after error: {Read(connection, "SELECT B")}");
}

using (var connection = Open(port, tls, mars: true))
{
    var reads = new List<string>();
    // Two open readers on one connection require MARS.
    using (var a = new SqlCommand("SELECT A", connection).ExecuteReader())
    using (var b = new SqlCommand("SELECT B", connection).ExecuteReader())
    {
        bool moreA = true, moreB = true;
        while (moreA || moreB)
        {
            if (moreA && (moreA = a.Read()))
            {
                reads.Add($"A={a.GetInt32(0)}");
            }
            if (moreB && (moreB = b.Read()))
            {
                reads.Add($"B={b.GetInt32(0)}");
            }
        }
    }
    output.WriteLine($"mars: {string.Join(' ', reads)}");
    // A batch longer than a packet, sent in several.
    output.WriteLine($"mars long: {Read(connection, "SELECT A /*" + new string('-', 5000) + "*/")}");
}

return 0;

static SqlConnection Open(int port, bool tls, bool mars)
{
    var connection = new SqlConnection(new SqlConnectionStringBuilder
    {
        DataSource = $"tcp:127.0.0.1,{port}",
        UserID = "reference",
        Password = "reference",
        // The plaintext mock answers ENCRYPT_NOT_SUP, which Optional accepts.
        // Mandatory fails rather than fall back, so the tls run is encrypted
        // end to end; the mock's certificate is self-signed.
        Encrypt = tls ? SqlConnectionEncryptOption.Mandatory : SqlConnectionEncryptOption.Optional,
        TrustServerCertificate = tls,
        Pooling = false,
        MultipleActiveResultSets = mars,
        ConnectTimeout = 15,
    }.ConnectionString);
    connection.Open();
    return connection;
}

static string Read(SqlConnection connection, string sql)
{
    using var command = new SqlCommand(sql, connection) { CommandTimeout = 15 };
    using var reader = command.ExecuteReader();
    var columns = string.Join(' ', Enumerable.Range(0, reader.FieldCount)
        .Select(i => $"{reader.GetName(i)}:{reader.GetDataTypeName(i)}"));
    var rows = new List<string>();
    while (reader.Read())
    {
        rows.Add(string.Join(',', Enumerable.Range(0, reader.FieldCount)
            .Select(i => Format(reader.GetValue(i)))));
    }
    return $"[{columns}] {string.Join(" | ", rows)}";
}

static string Format(object value) => value switch
{
    DBNull => "NULL",
    byte[] bytes => "0x" + Convert.ToHexString(bytes),
    string text => $"'{text}'",
    _ => Convert.ToString(value, CultureInfo.InvariantCulture)!,
};
