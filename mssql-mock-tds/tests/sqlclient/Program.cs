// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

// Independent client for mssql-mock-tds/tests/sqlclient_reference.rs: reads the
// fixtures that test registers and prints one line per scenario for it to compare.

using System.Data;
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
    output.WriteLine($"param: {ReadParameterized(connection, "SELECT PARAM", 42, "ok")}");
    output.WriteLine($"prepared: {ReadPrepared(connection, "SELECT PREP", "SELECT PREP2")}");
    output.WriteLine($"sp_prepare: {ReadExplicitPrepareLifecycle(connection, "SELECT PREP")}");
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
    output.WriteLine($"mars param: {ReadParameterized(connection, "SELECT PARAM", 42, "ok")}");
    output.WriteLine($"mars prepared: {ReadPrepared(connection, "SELECT PREP", "SELECT PREP2")}");
    output.WriteLine($"mars sp_prepare: {ReadExplicitPrepareLifecycle(connection, "SELECT PREP")}");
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
    return ReadCommand(command);
}

static string ReadParameterized(SqlConnection connection, string sql, int id, string name)
{
    using var command = new SqlCommand(sql, connection) { CommandTimeout = 15 };
    command.Parameters.Add("@id", SqlDbType.Int).Value = id;
    command.Parameters.Add("@name", SqlDbType.NVarChar, 16).Value = name;
    return ReadCommand(command);
}

static string ReadPrepared(SqlConnection connection, string sql1, string sql2)
{
    string first, second, third, fourth;
    using (var command = new SqlCommand(sql1, connection) { CommandTimeout = 15 })
    {
        var id = command.Parameters.Add("@id", SqlDbType.Int);
        var name = command.Parameters.Add("@name", SqlDbType.NVarChar, 16);
        command.Prepare();
        id.Value = 1;
        name.Value = "first";
        first = ReadCommand(command);
        id.Value = 2;
        name.Value = "second";
        second = ReadCommand(command);
        // Re-preparing with a new statement passes the prior handle to sp_prepexec.
        command.CommandText = sql2;
        command.Prepare();
        id.Value = 3;
        name.Value = "third";
        third = ReadCommand(command);
        id.Value = 4;
        name.Value = "fourth";
        fourth = ReadCommand(command);
    }
    return $"{first} ; {second} ; {third} ; {fourth}";
}

static string ReadExplicitPrepareLifecycle(SqlConnection connection, string sql)
{
    int handle;
    using (var prepare = new SqlCommand("sp_prepare", connection)
    {
        CommandType = CommandType.StoredProcedure,
        CommandTimeout = 15,
    })
    {
        var handleParam = prepare.Parameters.Add("@handle", SqlDbType.Int);
        handleParam.Direction = ParameterDirection.Output;
        prepare.Parameters.Add("@params", SqlDbType.NVarChar, 32).Value = "@id int";
        prepare.Parameters.Add("@stmt", SqlDbType.NVarChar, 64).Value = sql;
        prepare.ExecuteNonQuery();
        handle = (int)handleParam.Value;
    }

    string executed;
    using (var execute = new SqlCommand("sp_execute", connection)
    {
        CommandType = CommandType.StoredProcedure,
        CommandTimeout = 15,
    })
    {
        execute.Parameters.Add("@handle", SqlDbType.Int).Value = handle;
        execute.Parameters.Add("@id", SqlDbType.Int).Value = 9;
        executed = ReadCommand(execute);
    }

    using (var unprepare = new SqlCommand("sp_unprepare", connection)
    {
        CommandType = CommandType.StoredProcedure,
        CommandTimeout = 15,
    })
    {
        unprepare.Parameters.Add("@handle", SqlDbType.Int).Value = handle;
        unprepare.ExecuteNonQuery();
    }

    string afterUnprepare;
    using (var executeAfter = new SqlCommand("sp_execute", connection)
    {
        CommandType = CommandType.StoredProcedure,
        CommandTimeout = 15,
    })
    {
        executeAfter.Parameters.Add("@handle", SqlDbType.Int).Value = handle;
        executeAfter.Parameters.Add("@id", SqlDbType.Int).Value = 9;
        afterUnprepare = ReadCommand(executeAfter);
    }

    return $"handle={handle} exec={executed} after_unprepare={afterUnprepare}";
}

static string ReadCommand(SqlCommand command)
{
    using var reader = command.ExecuteReader();
    var columns = string.Join(' ', Enumerable.Range(0, reader.FieldCount)
        .Select(i => $"{reader.GetName(i)}:{reader.GetDataTypeName(i)}"));
    var rows = new List<string>();
    while (reader.Read())
    {
        rows.Add(string.Join(',', Enumerable.Range(0, reader.FieldCount)
            .Select(i => Format(reader.GetValue(i)))));
    }
    return rows.Count == 0 ? $"[{columns}]" : $"[{columns}] {string.Join(" | ", rows)}";
}

static string Format(object value) => value switch
{
    DBNull => "NULL",
    byte[] bytes => "0x" + Convert.ToHexString(bytes),
    string text => $"'{text}'",
    _ => Convert.ToString(value, CultureInfo.InvariantCulture)!,
};
