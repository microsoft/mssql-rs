// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
//
// C ABI of the mssql-sqlcmd static library. See src/ffi.rs for the contract.

#ifndef MSSQL_SQLCMD_H
#define MSSQL_SQLCMD_H

#include <stddef.h>
#include <stdint.h>

#ifdef _MSC_VER
#define MSSQL_SQLCMD_CALL __cdecl
#else
#define MSSQL_SQLCMD_CALL
#endif

#ifdef __cplusplus
extern "C" {
#endif

#define MSSQL_SQLCMD_OK 0
#define MSSQL_SQLCMD_NULL_ARGUMENT 1
#define MSSQL_SQLCMD_INVALID_STATE 2
#define MSSQL_SQLCMD_INTERNAL_ERROR 3
#define MSSQL_SQLCMD_INVALID_ARGUMENT 4
#define MSSQL_SQLCMD_UNSUPPORTED 5 /* not in this build: diagnostics when 32-bit */
#define MSSQL_SQLCMD_TELEMETRY_TIMEOUT 6

/* How the run ended: the end argument of mssql_sqlcmd_json_render. With the
   exit code and the errors recorded it decides executionStatus and
   operationOutcome. */
#define MSSQL_SQLCMD_RUN_FINISHED 0           /* the exit code and the errors recorded decide the outcome */
#define MSSQL_SQLCMD_RUN_CANCELED 1           /* e.g. Ctrl+C */
#define MSSQL_SQLCMD_RUN_INVALID_INVOCATION 2 /* the command line was rejected */

/* The library's version as a static, NUL-terminated UTF-8 string, e.g.
   "0.1.0". Do not free it. */
const char* MSSQL_SQLCMD_CALL mssql_sqlcmd_version(void);

/* UTF-16 text with an explicit length. It is not NUL-terminated and may
   contain embedded NULs. data may be NULL only where a value is optional, and
   then means "absent" (SQL NULL for a row value). An empty optional text is
   absent too, except a row value, which is then the empty string. Invalid
   UTF-16 is replaced with U+FFFD. */
typedef struct MssqlSqlcmdText {
    const uint16_t* data;
    size_t len; /* in UTF-16 code units, not bytes */
} MssqlSqlcmdText;
/* Sets the locale used by Rust-generated human text: the diagnose reports'
   prose, text and JSON. The JSON report's keys and the values tools match on
   (ids, names, codes, statuses) are the same in every locale. Native sqlcmd
   calls this once at startup with the language it resolved for SQLCMD.rll; on
   Windows this may be an LCID as decimal text, for example "1031". If never
   called, the library resolves the locale from the environment and then the
   user default UI language on Windows. The reports are translated into the
   10 languages sqlcmd's Windows installer ships SQLCMD.rll in; any other
   language, such as "1030" (Danish), is not recognized. Returns MSSQL_SQLCMD_INVALID_ARGUMENT
   when the locale is not recognized; English fallback is still selected. A
   NULL pointer with zero length is treated as an empty locale: it resets to
   English fallback and returns MSSQL_SQLCMD_INVALID_ARGUMENT. A NULL pointer
   with a nonzero length returns MSSQL_SQLCMD_NULL_ARGUMENT and leaves the
   locale unchanged. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_set_locale(MssqlSqlcmdText locale);

/* Product usage telemetry: one privacy-safe Application Insights event per run.
   On by default (the destination is built in); off when SQLCMD_TELEMETRY_OPTOUT
   is 1, true or yes, or when SQLCMD_TELEMETRY_CONNECTION_STRING is set to
   something that is not a valid connection string. Every function here is
   fail-open: failures are ignored and never affect sqlcmd. */

/* mssql_sqlcmd_telemetry_record_usage's command and format arguments. */
#define MSSQL_SQLCMD_COMMAND_NONE 0     /* not a command that is measured by name */
#define MSSQL_SQLCMD_COMMAND_DIAGNOSE 1
#define MSSQL_SQLCMD_FORMAT_ABSENT 0    /* --format was not given */
#define MSSQL_SQLCMD_FORMAT_JSON 1
#define MSSQL_SQLCMD_FORMAT_UNRECOGNIZED 2 /* given with a value that is not supported */
#define MSSQL_SQLCMD_FORMAT_MISSING 3   /* given with no value */

/* Records what this run is. Call once after the command line is parsed.
   sqlcmd_version is included only when it is a bounded version-like value.
   On Windows, a first run (no device ID yet) can wait up to 500 ms here while
   another first run creates it. */
void MSSQL_SQLCMD_CALL mssql_sqlcmd_telemetry_record_usage(
    MssqlSqlcmdText sqlcmd_version,
    int32_t command,
    int32_t format);

/* Nonzero when this run reports telemetry. Read the server properties only
   when it is. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_telemetry_enabled(void);

/* The SELECT that reads the server properties: four columns, in the order of
   MssqlSqlcmdServerInfo. A static NUL-terminated UTF-8 string with no statement
   terminator; do not free it. Send it in a batch sqlcmd already sends, ahead of
   a SET statement in that batch and separated from it by a newline or ';': the
   SET resets @@ROWCOUNT to 0, so no round trip is added and the session's
   @@ROWCOUNT is what it would be without telemetry. */
const char* MSSQL_SQLCMD_CALL mssql_sqlcmd_telemetry_server_info_query(void);

/* The row of that SELECT. A NULL column is data == NULL with len == 0. Each text
   is at most 128 UTF-16 code units. engine_edition is negative when not read. */
typedef struct MssqlSqlcmdServerInfo {
    int32_t engine_edition;
    MssqlSqlcmdText product_version;
    MssqlSqlcmdText os;
    MssqlSqlcmdText arch;
} MssqlSqlcmdServerInfo;

/* Records the server properties of the first successful connection, which
   completes the event and starts sending it. Later connections are ignored.
   Returns 0, 1 for a null pointer, or 3 on an internal error. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_telemetry_record_connection(
    const MssqlSqlcmdServerInfo* info);

/* Sends the event if it has not been sent, and waits for it for timeout_ms,
   capped at 500. Returns 0 when completed, off, or already started; 6 on
   timeout; or 3 on failure or panic. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_telemetry_shutdown(uint32_t timeout_ms);

/* A result-set column, as the driver describes it. Only the name is always
   given; a negative number or a NULL or empty type name means the driver did
   not expose it, and the field is left out of the document. */
typedef struct MssqlSqlcmdColumn {
    MssqlSqlcmdText name;        /* NULL or empty for an unnamed column */
    MssqlSqlcmdText driver_type; /* the type name exactly as the driver reports it */
    int64_t size;                /* characters or bytes */
    int32_t precision;
    int32_t scale;
    int32_t nullable;            /* 0 no, 1 yes, anything else unknown */
} MssqlSqlcmdColumn;

/* The document's connection object. A NULL or empty server or authentication
   is unknown (null); an unknown database, user or encrypt_mode is left out. */
typedef struct MssqlSqlcmdConnection {
    MssqlSqlcmdText server;
    MssqlSqlcmdText database;
    MssqlSqlcmdText authentication;
    int32_t encrypt; /* 1 encrypted, 0 not, anything else (-1) unknown: left out */
    MssqlSqlcmdText encrypt_mode; /* what was asked for: mandatory, optional or strict */
    int32_t trust_server_certificate; /* 1 trusted unvalidated, 0 validated, anything else: left out */
    MssqlSqlcmdText user; /* the login name of a SQL login; NULL or empty: left out */
} MssqlSqlcmdConnection;

/* MssqlSqlcmdMessage.category: the class of an error the caller knows. 0 leaves
   it to the library, which derives it from the number, the SQLSTATE and where
   the run is. Any other value than these is MSSQL_SQLCMD_INVALID_ARGUMENT, and
   nothing is recorded. */
#define MSSQL_SQLCMD_CATEGORY_DERIVE 0
#define MSSQL_SQLCMD_CATEGORY_CONNECTION 1
#define MSSQL_SQLCMD_CATEGORY_AUTHENTICATION 2
#define MSSQL_SQLCMD_CATEGORY_QUERY 3
#define MSSQL_SQLCMD_CATEGORY_CANCELLATION 4
#define MSSQL_SQLCMD_CATEGORY_TIMEOUT 5
#define MSSQL_SQLCMD_CATEGORY_UNSUPPORTED_OPERATION 6

/* A message or error, with what the console shows for it. Every text but text
   is optional (NULL or empty when absent). */
typedef struct MssqlSqlcmdMessage {
    int32_t is_error;          /* non-zero for an error; an informational one (class 10 or lower, or a
                                  01xxx SQLSTATE other than 01000 without a number) is not one, unless
                                  category is set */
    int32_t number;            /* Msg; 0 when none */
    int32_t severity;          /* Level */
    int32_t state;
    int32_t line;              /* 0 or less when the server reported none */
    MssqlSqlcmdText server;    /* the server that sent it */
    MssqlSqlcmdText procedure; /* the stored procedure it came from */
    MssqlSqlcmdText source;    /* who reported it when not the server: the driver, or "Sqlcmd" */
    MssqlSqlcmdText sql_state; /* the ODBC SQLSTATE */
    MssqlSqlcmdText text;      /* required */
    int32_t category;          /* MSSQL_SQLCMD_CATEGORY_*, for an error; a non-zero one makes the message
                                  an error whatever its SQLSTATE or severity */
} MssqlSqlcmdMessage;

/* Opaque document handle. Not thread-safe: calls on one handle, including
   mssql_sqlcmd_json_free, must not run concurrently. Different handles are
   independent. */
typedef struct MssqlSqlcmdJsonDocument MssqlSqlcmdJsonDocument;

/* Creates a document and starts its clock (startTime, durationMs), so create
   it at startup, before connecting. Returns NULL only if an internal panic was
   caught; check for it, since every other entry point accepts NULL and just
   returns MSSQL_SQLCMD_NULL_ARGUMENT. */
MssqlSqlcmdJsonDocument* MSSQL_SQLCMD_CALL mssql_sqlcmd_json_new(void);
void MSSQL_SQLCMD_CALL mssql_sqlcmd_json_free(MssqlSqlcmdJsonDocument* document);

/* Bracket a connection attempt; the time between becomes connectMs.
   server_version may be NULL or empty when unknown. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_json_connecting(MssqlSqlcmdJsonDocument* document);
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_json_connected(
    MssqlSqlcmdJsonDocument* document,
    MssqlSqlcmdText server_version);

/* A batch sent to the server. text is the batch as sent, or NULL or empty to
   leave it out. Beginning a batch ends any batch still running, and closes a
   result set still open without a count, so the new batch's rows cannot land
   in it. That close is not reported here; a following mssql_sqlcmd_json_add_row
   or mssql_sqlcmd_json_end_result_set returns MSSQL_SQLCMD_INVALID_STATE. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_json_begin_batch(
    MssqlSqlcmdJsonDocument* document,
    MssqlSqlcmdText text);
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_json_end_batch(MssqlSqlcmdJsonDocument* document);

/* The -p/-p1 values for the latest batch, even after end_batch.
   packet_size is 0 when unknown. transactions must be positive, and rates
   finite and non-negative; otherwise returns MSSQL_SQLCMD_INVALID_STATE.
   No batch yet also returns MSSQL_SQLCMD_INVALID_STATE. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_json_set_batch_statistics(
    MssqlSqlcmdJsonDocument* document,
    uint32_t packet_size,
    uint32_t transactions,
    uint64_t total_ms,
    double average_ms,
    double per_second);

/* columns may be NULL when column_count is 0. The previous result set must have
   been ended: starting one while another is open is MSSQL_SQLCMD_INVALID_STATE,
   and closes the open one without a count, so no later row can land in it. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_json_begin_result_set(
    MssqlSqlcmdJsonDocument* document,
    const MssqlSqlcmdColumn* columns,
    size_t column_count);

/* A NULL value data is SQL NULL. values may be NULL when value_count is 0. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_json_add_row(
    MssqlSqlcmdJsonDocument* document,
    const MssqlSqlcmdText* values,
    size_t value_count);

/* Ends the current result set with its "(n rows affected)" when has_count is
   non-zero, or with none (SET NOCOUNT ON). */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_json_end_result_set(
    MssqlSqlcmdJsonDocument* document,
    int32_t has_count,
    int64_t count);

/* The "(n rows affected)" of a statement that returned no result set. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_json_add_rows_affected(
    MssqlSqlcmdJsonDocument* document,
    int64_t count);

int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_json_add_message(
    MssqlSqlcmdJsonDocument* document,
    const MssqlSqlcmdMessage* message);

/* The server names sqlcmd -L (or -Lc) discovered, as one serverList entry, in
   the order given, duplicates included. count may be 0 (servers may then be
   NULL) for a discovery that found nothing: the list is present and empty. A
   failed discovery adds no list; report its errors with add_message. The entry
   implies no connection. Unlike a row value, a server whose data is NULL is not
   allowed: it returns MSSQL_SQLCMD_NULL_ARGUMENT and records nothing; an empty
   text with non-NULL data is the empty string. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_json_add_server_list(
    MssqlSqlcmdJsonDocument* document,
    const MssqlSqlcmdText* servers,
    size_t count);

/* Renders the document as UTF-16 into *out, with its length in UTF-16 code
   units (not bytes) in *out_len. Release it with mssql_sqlcmd_free_text,
   passing that same length back. The document still has to be freed. On failure
   *out is NULL and *out_len is 0: each one passed is cleared first, before the
   handle is checked, so even a NULL document or the other output being NULL
   leaves them so. end is a MSSQL_SQLCMD_RUN_* value. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_json_render(
    MssqlSqlcmdJsonDocument* document,
    MssqlSqlcmdText version,
    MssqlSqlcmdConnection connection,
    int32_t exit_code,
    int32_t end,
    const uint16_t** out,
    size_t* out_len);

/* text and len (UTF-16 code units) exactly as mssql_sqlcmd_json_render returned them. */
void MSSQL_SQLCMD_CALL mssql_sqlcmd_free_text(const uint16_t* text, size_t len);

/* sqlcmd diagnose -------------------------------------------------------- */

#define MSSQL_SQLCMD_AUTH_SQL_PASSWORD 0 /* user and password */
#define MSSQL_SQLCMD_AUTH_INTEGRATED 1   /* Windows; Kerberos elsewhere */
/* Microsoft Entra (-G). With driver_connect, sqlcmd's own driver logs in with
   it. Without it, diagnose acquires the token itself for
   MSSQL_SQLCMD_AUTH_ENTRA_INTEGRATED (when the server requires Microsoft Entra)
   and for the data source methods below; with MSSQL_SQLCMD_AUTH_ENTRA_PASSWORD,
   which has no credential provider yet, it goes as far as the server's request
   for a token, and the login is not evaluated. */
#define MSSQL_SQLCMD_AUTH_ENTRA_PASSWORD 2     /* -G -U: user and password */
#define MSSQL_SQLCMD_AUTH_ENTRA_ACCESS_TOKEN 3 /* -G -P without -U: password is
                                                  the -P value, the file sqlcmd
                                                  reads the access token from */
#define MSSQL_SQLCMD_AUTH_ENTRA_INTEGRATED 4   /* -G without -U or -P
                                                  (ActiveDirectoryIntegrated):
                                                  Microsoft Entra when the
                                                  server's pre-login answer
                                                  requires it on an encrypted
                                                  connection, Windows
                                                  authentication (Kerberos
                                                  elsewhere) otherwise */
/* A login method from outside the ones above, which today only a data source
   can give (-D, Linux and macOS: its Authentication keyword, e.g.
   ActiveDirectoryMsi). request->authentication_name is required (not NULL, not
   empty, not only whitespace) and names it; surrounding whitespace is trimmed
   (the name is reported trimmed); the name of a method the library evaluates
   (SqlPassword, ActiveDirectoryPassword, ActiveDirectoryIntegrated, in any
   case) is invalid here: pass those as their own authentication values.
   authentication_source and authentication_source_name
   say where it came from. sqlcmd's own driver logs in with it. diagnose
   reports the method by name, makes no login of its own, assumes nothing
   about user and password (they may be absent; they are ignored and never
   reported) and says in a limitation that it does not evaluate the method:
   the result of driver_connect is authoritative. */
#define MSSQL_SQLCMD_AUTH_OTHER 5

/* Microsoft Entra methods a data source's Authentication keyword gives (-D,
   Linux and macOS). diagnose acquires the token itself, through the shared
   credential providers, so the login is evaluated; sqlcmd's own driver is still
   the connection that decides the result. Pass these instead of
   MSSQL_SQLCMD_AUTH_OTHER to have the method evaluated; a caller that passes
   the same keyword as MSSQL_SQLCMD_AUTH_OTHER gets today's report, which does
   not evaluate it. */
#define MSSQL_SQLCMD_AUTH_ENTRA_SERVICE_PRINCIPAL 6 /* ActiveDirectoryServicePrincipal:
                                                       user is the UID (client
                                                       id), password the PWD
                                                       (client secret); both
                                                       required, never
                                                       reported */
#define MSSQL_SQLCMD_AUTH_ENTRA_MANAGED_IDENTITY 7  /* ActiveDirectoryMsi: user is
                                                       the UID (client id of a
                                                       user-assigned identity),
                                                       NULL or empty for the
                                                       system-assigned one;
                                                       password is ignored */
#define MSSQL_SQLCMD_AUTH_ENTRA_INTERACTIVE 8       /* ActiveDirectoryInteractive:
                                                       user is the UID (the
                                                       account the sign-in window
                                                       starts with), NULL or
                                                       empty for none; password
                                                       is ignored. On Windows the
                                                       window is shown only when
                                                       driver_connect made no
                                                       attempt, and the sign-in has
                                                       to finish within the time
                                                       limit (-l); elsewhere the
                                                       operating-system identity
                                                       signs in, as in the ODBC
                                                       driver */

#define MSSQL_SQLCMD_ENCRYPT_OPTIONAL 0  /* -No */
#define MSSQL_SQLCMD_ENCRYPT_MANDATORY 1 /* -N, -Nm (sqlcmd's default) */
#define MSSQL_SQLCMD_ENCRYPT_STRICT 2    /* -Ns */

#define MSSQL_SQLCMD_REPORT_TEXT 0
#define MSSQL_SQLCMD_REPORT_JSON 1

/* How far the diagnosis goes; each depth includes the ones before it.
   Connection input makes no DNS lookup, SQL Server Browser query or
   connection; it reads a -G -P access token file from the path given, which
   can be on a network share. */
#define MSSQL_SQLCMD_DEPTH_DEFAULT -1             /* session validation */
#define MSSQL_SQLCMD_DEPTH_CONNECTION_INPUT 0     /* parse -S; a -G -P token file */
#define MSSQL_SQLCMD_DEPTH_ENDPOINT_RESOLUTION 1  /* + DNS, SQL Server Browser */
#define MSSQL_SQLCMD_DEPTH_NETWORK_REACHABILITY 2 /* + TCP connect */
#define MSSQL_SQLCMD_DEPTH_CONNECTION_ATTEMPT 3   /* + one connection attempt */
#define MSSQL_SQLCMD_DEPTH_SESSION_VALIDATION 4   /* + a minimal query */

#define MSSQL_SQLCMD_SOURCE_UNKNOWN 0
#define MSSQL_SQLCMD_SOURCE_COMMAND_LINE 1
#define MSSQL_SQLCMD_SOURCE_ENVIRONMENT 2
#define MSSQL_SQLCMD_SOURCE_DEFAULT 3
#define MSSQL_SQLCMD_SOURCE_DSN 4 /* the ODBC data source given with -D; its
                                     *_source_name names it (or, when empty,
                                     dsn does) */

/* dsn_status: what sqlcmd found for the data source -D names (Linux and
   macOS; sqlcmd on Windows treats -D as obsolete). */
#define MSSQL_SQLCMD_DSN_NONE 0      /* no -D */
#define MSSQL_SQLCMD_DSN_FOUND 1     /* found: the settings it supplied carry
                                        MSSQL_SQLCMD_SOURCE_DSN, and server is
                                        the server it names */
#define MSSQL_SQLCMD_DSN_NOT_FOUND 2 /* not in the user or system odbc.ini,
                                        or names no driver; server may be
                                        empty */
#define MSSQL_SQLCMD_DSN_NO_SERVER 3 /* found, but names no server: as the
                                        driver does then, server is the data
                                        source name (MSSQL_SQLCMD_SOURCE_DEFAULT);
                                        the other settings it supplied carry
                                        MSSQL_SQLCMD_SOURCE_DSN */

/* application_intent, as -K sets it. */
#define MSSQL_SQLCMD_INTENT_DEFAULT 0    /* not given: read-write */
#define MSSQL_SQLCMD_INTENT_READ_WRITE 1
#define MSSQL_SQLCMD_INTENT_READ_ONLY 2  /* -K ReadOnly */

/* ip_address_preference, as the data source's IpAddressPreference sets it. */
#define MSSQL_SQLCMD_IP_PREFERENCE_DEFAULT 0          /* not given: IPv4 first */
#define MSSQL_SQLCMD_IP_PREFERENCE_IPV4_FIRST 1
#define MSSQL_SQLCMD_IP_PREFERENCE_IPV6_FIRST 2
#define MSSQL_SQLCMD_IP_PREFERENCE_PLATFORM_DEFAULT 3 /* UsePlatformDefault */

/* transparent_network_ip_resolution, as the data source's
   TransparentNetworkIPResolution sets it. */
#define MSSQL_SQLCMD_TNIR_DEFAULT 0 /* not given */
#define MSSQL_SQLCMD_TNIR_ENABLED 1
#define MSSQL_SQLCMD_TNIR_DISABLED 2
/* One diagnostic record of sqlcmd's own driver connection, as sqlcmd reads it. */
typedef struct MssqlSqlcmdDriverRecord {
    MssqlSqlcmdText sql_state; /* the ODBC SQLSTATE */
    int32_t native_error;      /* SQL Server's error number or the driver's; 0 for none */
    int32_t severity;          /* SQL Server's severity; -1 for a record the driver raised */
    int32_t state;             /* SQL Server's state; -1 for none */
    MssqlSqlcmdText message;   /* without the driver's [vendor][component] prefix */
    MssqlSqlcmdText line;      /* the line sqlcmd prints for it; NULL or empty for none */
} MssqlSqlcmdDriverRecord;

/* What sqlcmd's own driver connection did; filled by the callback. */
typedef struct MssqlSqlcmdDriverResult {
    int32_t connected;         /* non-zero when the connection succeeded */
    int64_t connect_ms;        /* connection/setup from callback entry; excludes query/disconnect */
    int32_t query_failed;      /* non-zero when the query ran and failed */
    int64_t query_ms;          /* minimal query only; excludes disconnect/result cleanup */
    const MssqlSqlcmdText* values; /* the query's first row; a NULL data is SQL NULL.
                                      Values 3 to 6 are optional and positional: the
                                      server version as SQL_DBMS_VER gives it (e.g.
                                      17.00.4085, not ProductVersion), the transport
                                      (e.g. TCP), the server name and the database.
                                      Pass NULL data for one that is not known;
                                      value_count may end after the last one given */
    size_t value_count;
    const MssqlSqlcmdDriverRecord* records; /* the connection's, then the query's */
    size_t record_count;
    MssqlSqlcmdText driver_name; /* e.g. "Microsoft ODBC Driver 18 for SQL Server" */
    size_t connect_record_count; /* prefix of records from connecting; <= record_count */
} MssqlSqlcmdDriverResult;

/* sqlcmd's own driver connection: connects with sqlcmd's driver and settings
   within timeout_seconds, runs query when it is not NULL or empty, disconnects,
   and fills *result. Returns MSSQL_SQLCMD_OK (a failed connection is a result,
   not an error). Called at most once per diagnosis, on the thread that called
   mssql_sqlcmd_diagnostics_run; what *result points to must stay valid until
   that call returns. A non-zero status may supply diagnostic records with
   the same buffer lifetime; its connection and row are not successful. */
typedef int32_t (MSSQL_SQLCMD_CALL *MssqlSqlcmdDriverConnect)(
    void* context,
    MssqlSqlcmdText query,
    int32_t timeout_seconds,
    MssqlSqlcmdDriverResult* result);

typedef struct MssqlSqlcmdDiagnosticsRequest {
    MssqlSqlcmdText server;   /* -S; required unless invalid_reason is given */
    MssqlSqlcmdText database; /* -d; NULL or empty for the login's default */
    int32_t authentication;   /* MSSQL_SQLCMD_AUTH_* */
    MssqlSqlcmdText user;     /* -U; required (not NULL) for a valid SqlPassword
                                 or Entra password request */
    MssqlSqlcmdText password; /* -P; required (not NULL, may be empty) likewise;
                                 for an Entra access token, the token file,
                                 required */
    int32_t encrypt;          /* MSSQL_SQLCMD_ENCRYPT_* */
    int32_t trust_server_certificate; /* -C: non-zero to trust */
    MssqlSqlcmdText host_name_in_certificate; /* -F; NULL or empty if not given */
    int32_t login_timeout_seconds; /* -l; 0 or less for the default */
    int32_t depth;            /* MSSQL_SQLCMD_DEPTH_* */
    int32_t local_detail;     /* non-zero: show database and user names */
    MssqlSqlcmdText invalid_reason; /* why sqlcmd rejected the request; NULL or
                                       empty when it is valid */
    int32_t server_source;
    int32_t database_source;
    int32_t user_source;
    int32_t authentication_source;
    int32_t encrypt_source;
    int32_t trust_server_certificate_source;
    int32_t host_name_in_certificate_source;
    int32_t login_timeout_source;
    MssqlSqlcmdText server_source_name;
    MssqlSqlcmdText database_source_name;
    MssqlSqlcmdText user_source_name;
    MssqlSqlcmdText authentication_source_name;
    MssqlSqlcmdText encrypt_source_name;
    MssqlSqlcmdText trust_server_certificate_source_name;
    MssqlSqlcmdText host_name_in_certificate_source_name;
    MssqlSqlcmdText login_timeout_source_name;
    MssqlSqlcmdText dsn;      /* -D: the data source name given to -S; NULL or
                                 empty without -D */
    int32_t dsn_status;       /* MSSQL_SQLCMD_DSN_* */
    /* sqlcmd's own driver connection, or NULL. When given, the connection
       attempt and session validation are made through it and decide the
       result; mssql-tds then only adds evidence where the driver's errors
       leave the cause open. */
    MssqlSqlcmdDriverConnect driver_connect;
    void* driver_context;       /* passed to driver_connect as it is */
    /* Appended in 0.1.x: a caller that leaves them zeroed gets the defaults. */
    int32_t application_intent; /* -K: MSSQL_SQLCMD_INTENT_*; 0 when not given */
    int32_t multi_subnet_failover; /* -M: non-zero for MultiSubnetFailover */
    int32_t packet_size;        /* -a: bytes, 512 to 32767; 0 for the default */
    int32_t dedicated_admin;    /* -A: non-zero for a dedicated administrator
                                   connection (admin: before the server,
                                   unless dsn names it) */
    MssqlSqlcmdText workstation_name; /* -H; its source distinguishes omitted from explicitly empty */
    int32_t application_intent_source;
    int32_t multi_subnet_failover_source;
    int32_t packet_size_source;
    int32_t dedicated_admin_source;
    int32_t workstation_name_source;
    MssqlSqlcmdText application_intent_source_name;
    MssqlSqlcmdText multi_subnet_failover_source_name;
    MssqlSqlcmdText packet_size_source_name;
    MssqlSqlcmdText dedicated_admin_source_name;
    MssqlSqlcmdText workstation_name_source_name;
    /* Appended in 0.1.x: the data source's connection settings that diagnose
       reports (and passes server_spn, attach_db_file, server_certificate and
       ip_address_preference to its own client); a caller
       that leaves them zeroed gets the defaults. A source is MSSQL_SQLCMD_SOURCE_*. */
    MssqlSqlcmdText server_spn;         /* ServerSPN; NULL or empty when not given */
    MssqlSqlcmdText attach_db_file;     /* AttachDBFileName; NULL or empty when not given */
    MssqlSqlcmdText server_certificate; /* -J or ServerCertificate: a certificate
                                           file; NULL or empty when not given */
    MssqlSqlcmdText failover_partner;   /* Failover_Partner; reported only: the
                                           diagnostic client does not fail over */
    int32_t ip_address_preference;      /* MSSQL_SQLCMD_IP_PREFERENCE_* */
    int32_t transparent_network_ip_resolution; /* MSSQL_SQLCMD_TNIR_*; reported only:
                                                  the diagnostic client does not model it */
    int32_t server_spn_source;
    int32_t attach_db_file_source;
    int32_t server_certificate_source;
    int32_t failover_partner_source;
    int32_t ip_address_preference_source;
    int32_t transparent_network_ip_resolution_source;
    MssqlSqlcmdText server_spn_source_name;
    MssqlSqlcmdText attach_db_file_source_name;
    MssqlSqlcmdText server_certificate_source_name;
    MssqlSqlcmdText failover_partner_source_name;
    MssqlSqlcmdText ip_address_preference_source_name;
    MssqlSqlcmdText transparent_network_ip_resolution_source_name;
    /* Appended after the settings above; zeroed (NULL, 0) leaves them off. */
    MssqlSqlcmdText authentication_name; /* the method of MSSQL_SQLCMD_AUTH_OTHER,
                                            e.g. ActiveDirectoryMsi: required (not
                                            NULL, not empty, not only whitespace;
                                            surrounding whitespace is trimmed)
                                            with it, never the name of a modeled
                                            method; ignored otherwise */
    int32_t client_certificate_set;      /* 0 or 1 (any other value is invalid):
                                            the data source sets ClientCertificate
                                            (mutual TLS). Only that it is set,
                                            never its value, which can carry the
                                            private key's password. Requires a
                                            found data source (dsn_status FOUND
                                            or NO_SERVER), which is its source.
                                            diagnose then makes no TLS handshake
                                            of its own (no certificate details or
                                            TLS timing, no login of its own) and
                                            says so in a limitation: the result
                                            of driver_connect is authoritative */
} MssqlSqlcmdDiagnosticsRequest;

/* Diagnoses the connection up to request->depth (name resolution, SQL Server
   Browser, TCP connect, one connection attempt with its pre-login, TLS and
   login phases, then a minimal query) and renders the report as text or JSON
   (format: MSSQL_SQLCMD_REPORT_*) into *out / *out_len as UTF-16. Release it
   with mssql_sqlcmd_free_text. *exit_code is sqlcmd's exit code: 0 passed,
   1 issue detected, 2 inconclusive or not evaluated, 3 partial, 4 canceled,
   5 internal failure, 6 invalid invocation. A failed connection still returns
   MSSQL_SQLCMD_OK with a report; on an error *out is NULL and *exit_code 5.
   32-bit builds return MSSQL_SQLCMD_UNSUPPORTED (mssql-tds is 64-bit only).
   version is sqlcmd's, for the JSON report. Blocks until the diagnosis ends. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_diagnostics_run(
    const MssqlSqlcmdDiagnosticsRequest* request,
    MssqlSqlcmdText version,
    int32_t format,
    const uint16_t** out,
    size_t* out_len,
    int32_t* exit_code);

/* Cancels the diagnosis mssql_sqlcmd_diagnostics_run is running: it returns
   soon after with the checks that finished, the others skipped as canceled,
   and exit code 4. Callable from any thread, a console control or signal
   handler included (it only updates an atomic, without locking). Does nothing
   when no diagnosis is running, and never cancels a later one. 32-bit builds
   return MSSQL_SQLCMD_UNSUPPORTED. */
int32_t MSSQL_SQLCMD_CALL mssql_sqlcmd_diagnostics_cancel(void);
#ifdef __cplusplus
}
#endif

#endif /* MSSQL_SQLCMD_H */
