// Copyright (c) Microsoft Corporation. All rights reserved.
// odbc_test_utils.cpp  –  Diagnostic and connection-string helpers.

#include "odbc_test_fixture.h"
#include <algorithm>
#include <cstdint>
#include <limits>
#include <sstream>
#include <stdexcept>

#ifndef _WIN32
#include <cerrno>
#include <cctype>
#include <iconv.h>
#include <langinfo.h>

namespace {

std::string NativeCodeset() {
    const char* codeset = nl_langinfo(CODESET);
    std::string name;
    for (const unsigned char ch : std::string(codeset == nullptr ? "" : codeset)) {
        name += static_cast<char>(std::toupper(ch));
    }
    if (name == "UTF8" || name == "UTF-8") {
        return "UTF-8";
    }
    if (name == "UTF-32LE") {
        return "UTF-32LE";
    }
    if (name == "BIG5" || name == "BIG5-HKSCS") {
        return "CP950";
    }
    if (name == "GB2312" || name == "GBK") {
        return "CP936";
    }
    for (const char* supported : {
             "GB18030", "CP437", "CP850", "CP874", "CP932", "CP936", "CP949", "CP950",
             "CP1250", "CP1251", "CP1252", "CP1253", "CP1254", "CP1255", "CP1256", "CP1257", "CP1258"}) {
        if (name == supported) {
            return name;
        }
    }
    for (const int part : {1, 2, 3, 4, 5, 6, 7, 8, 9, 13, 15}) {
        for (const char* prefix : {
                 "ISO-8859-", "8859_", "ISO8859-", "ISO8859", "ISO_8859-", "ISO_8859_"}) {
            if (name == prefix + std::to_string(part)) {
                return "ISO8859-" + std::to_string(part);
            }
        }
    }
    // C/POSIX's ASCII codeset and unsupported locales use the UTF-8 fallback.
    return "UTF-8";
}

std::string ConvertNativeTestText(const std::string& inputText, const std::string& encoding,
                                  bool allowReplacement, bool* usedDefault,
                                  const std::string& sourceEncoding = "UTF-8") {
    if (inputText.size() > (std::string{}.max_size() - 16) / 4) {
        throw std::length_error("test value exceeds conversion buffer limit");
    }
    std::string result(inputText.size() * 4 + 16, '\0');
    struct Converter {
        iconv_t value;
        ~Converter() {
            if (value != reinterpret_cast<iconv_t>(-1)) {
                iconv_close(value);
            }
        }
    };
    while (true) {
        Converter converter{iconv_open(encoding.c_str(), sourceEncoding.c_str())};
        if (converter.value == reinterpret_cast<iconv_t>(-1)) {
            throw std::runtime_error("iconv_open failed for " + encoding);
        }
        char* input = const_cast<char*>(inputText.data());
        size_t inputLeft = inputText.size();
        char* output = result.data();
        size_t outputLeft = result.size();
        bool attemptUsedDefault = false;
        bool retry = false;
        while (inputLeft != 0) {
            const size_t converted =
                iconv(converter.value, &input, &inputLeft, &output, &outputLeft);
            if (converted != static_cast<size_t>(-1)) {
                break;
            }
            if (errno == E2BIG) {
                if (result.size() > result.max_size() / 2) {
                    throw std::length_error("native test conversion output exceeds buffer limit");
                }
                result.resize(result.size() * 2);
                retry = true;
                break;
            }
            if (errno != EILSEQ || !allowReplacement) {
                throw std::runtime_error("iconv native test conversion failed: " +
                                         std::to_string(errno));
            }
            // Input was validated before native conversion. If transliteration
            // fails, the native converter substitutes once per UTF-16 code unit.
            const unsigned char lead = static_cast<unsigned char>(*input);
            const size_t sourceBytes =
                lead < 0x80 ? 1 : lead < 0xE0 ? 2 : lead < 0xF0 ? 3 : 4;
            const size_t replacements = sourceBytes == 4 ? 2 : 1;
            if (sourceBytes > inputLeft || replacements > outputLeft) {
                throw std::runtime_error("iconv substitution exceeds test buffer");
            }
            std::fill_n(output, replacements, '?');
            input += sourceBytes;
            inputLeft -= sourceBytes;
            output += replacements;
            outputLeft -= replacements;
            attemptUsedDefault = true;
        }
        if (retry) {
            continue;
        }
        while (true) {
            const size_t flushed = iconv(converter.value, nullptr, nullptr, &output, &outputLeft);
            if (flushed != static_cast<size_t>(-1)) {
                break;
            }
            if (errno != E2BIG) {
                throw std::runtime_error("iconv native test flush failed: " +
                                         std::to_string(errno));
            }
            if (result.size() > result.max_size() / 2) {
                throw std::length_error("native test conversion output exceeds buffer limit");
            }
            result.resize(result.size() * 2);
            retry = true;
            break;
        }
        if (retry) {
            continue;
        }
        result.resize(result.size() - outputLeft);
        if (usedDefault != nullptr && attemptUsedDefault) {
            *usedDefault = true;
        }
        return result;
    }
}

std::string CodePageIconvName(unsigned codePage, bool transliterate = true) {
    switch (codePage) {
        case 437:
        case 850:
        case 874:
        case 932:
        case 936:
        case 949:
        case 950:
        case 1250:
        case 1251:
        case 1252:
        case 1253:
        case 1254:
        case 1255:
        case 1256:
        case 1257:
        case 1258:
            break;
        default:
            throw std::invalid_argument("unsupported test code page " +
                                        std::to_string(codePage));
    }
    std::string encoding = "CP" + std::to_string(codePage);
#if defined(__GLIBC__) || defined(__APPLE__)
    if (transliterate) {
        encoding += "//TRANSLIT";
    }
#else
    (void)transliterate;
#endif
    return encoding;
}

}  // namespace
#endif

// ---------------------------------------------------------------------------
// ODBCTestUtils
// ---------------------------------------------------------------------------

std::string ODBCTestUtils::GetDiagState(SQLSMALLINT handleType,
                                        SQLHANDLE handle) {
    SQLTCHAR state[8] = {};
    SQLINTEGER nativeErr = 0;
    SQLTCHAR msg[512] = {};
    SQLSMALLINT msgLen = 0;

    SQLRETURN rc = SQLGetDiagRec(handleType, handle, 1, state, &nativeErr,
                                 msg,
                                 static_cast<SQLSMALLINT>(sizeof(msg) / sizeof(SQLTCHAR)),
                                 &msgLen);
    if (SQL_SUCCEEDED(rc)) {
        return ToNarrow(SqlTString(state));
    }
    return "";
}

bool ODBCTestUtils::HasDiagState(SQLSMALLINT handleType, SQLHANDLE handle,
                                 const std::string& target) {
    SQLTCHAR state[8] = {};
    SQLINTEGER nativeErr = 0;
    SQLTCHAR msg[512] = {};
    SQLSMALLINT msgLen = 0;

    for (SQLSMALLINT recNum = 1; ; recNum++) {
        SQLRETURN rc = SQLGetDiagRec(handleType, handle, recNum, state, &nativeErr,
                                     msg,
                                     static_cast<SQLSMALLINT>(sizeof(msg) / sizeof(SQLTCHAR)),
                                     &msgLen);
        if (rc != SQL_SUCCESS && rc != SQL_SUCCESS_WITH_INFO) {
            break;
        }
        if (ToNarrow(SqlTString(state)) == target) {
            return true;
        }
    }
    return false;
}

std::string ODBCTestUtils::GetDiagMessage(SQLSMALLINT handleType,
                                          SQLHANDLE handle) {
    SQLTCHAR state[8] = {};
    SQLINTEGER nativeErr = 0;
    SQLTCHAR msg[1024] = {};
    SQLSMALLINT msgLen = 0;
    std::ostringstream oss;
    bool found = false;

    for (SQLSMALLINT recNum = 1; ; recNum++) {
        SQLRETURN rc = SQLGetDiagRec(handleType, handle, recNum, state, &nativeErr,
                                     msg,
                                     static_cast<SQLSMALLINT>(sizeof(msg) / sizeof(SQLTCHAR)),
                                     &msgLen);
        if (rc != SQL_SUCCESS && rc != SQL_SUCCESS_WITH_INFO) {
            break;
        }
        if (found) {
            oss << " | ";
        }
        oss << "[" << ToNarrow(SqlTString(state)) << "] "
            << ToNarrow(SqlTString(msg))
            << " (native=" << nativeErr << ")";
        found = true;
    }
    return found ? oss.str() : "(no diagnostic)";
}

SqlTString ODBCTestUtils::BuildConnectionString(bool include_database) {
    auto& cfg = ODBCTestConfig::Instance();

    // If a full connection string override is provided, use it directly.
    if (cfg.HasConnStr()) {
        return ToSqlTStr(cfg.ConnStr());
    }

    std::ostringstream cs;

    // DSN-based connection  (like LTM tests)
    if (cfg.HasDSN()) {
        cs << "DSN=" << cfg.DSN() << ";";
    } else {
        // DSN-less: specify driver + server
        cs << "Driver={" << cfg.Driver() << "};";
        cs << "Server=" << cfg.Server() << ";";
    }

    if (include_database) {
        cs << "Database=" << cfg.Database() << ";";
    }
    cs << "TrustServerCertificate=" << cfg.TrustCert() << ";";

    if (!cfg.Encrypt().empty()) {
        cs << "Encrypt=" << cfg.Encrypt() << ";";
    }

    if (cfg.HasCredentials()) {
        cs << "Uid=" << cfg.Uid() << ";";
        cs << "Pwd=" << cfg.Pwd() << ";";
    } else {
        // Windows integrated auth
        cs << "Trusted_Connection=Yes;";
    }

    return ToSqlTStr(cs.str());
}

SqlTString ODBCTestUtils::ToSqlTStr(const std::string& s) {
    return SqlTString(s.begin(), s.end());
}

std::u16string ODBCTestUtils::ToSqlWStr(const SqlTString& s) {
    if (s.empty()) {
        return {};
    }
#if defined(UNICODE) || defined(_UNICODE)
    std::u16string result;
    for (const auto value : s) {
        const auto code_point = static_cast<std::uint32_t>(value);
        if (code_point <= 0xFFFF) {
            result.push_back(static_cast<char16_t>(code_point));
        } else if (code_point <= 0x10FFFF) {
            const auto supplementary = code_point - 0x10000;
            result.push_back(static_cast<char16_t>(0xD800 + (supplementary >> 10)));
            result.push_back(static_cast<char16_t>(0xDC00 + (supplementary & 0x3FF)));
        } else {
            throw std::runtime_error("wide test string contains an invalid Unicode code point");
        }
    }
    return result;
#else
    const std::string client_bytes(s.begin(), s.end());
    const auto utf8 = ClientBytesToUtf8(client_bytes);
#ifdef _WIN32
    if (utf8.size() > static_cast<size_t>((std::numeric_limits<int>::max)())) {
        throw std::length_error("connection string exceeds Windows conversion limit");
    }
    const int input_size = static_cast<int>(utf8.size());
    const int wide_size =
        MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, utf8.data(), input_size, nullptr, 0);
    if (wide_size == 0) {
        throw std::runtime_error("MultiByteToWideChar sizing failed: " +
                                 std::to_string(GetLastError()));
    }
    std::wstring wide(wide_size, L'\0');
    if (MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, utf8.data(), input_size, wide.data(),
                            wide_size) != wide_size) {
        throw std::runtime_error("MultiByteToWideChar conversion failed: " +
                                 std::to_string(GetLastError()));
    }
    return std::u16string(wide.begin(), wide.end());
#else
    const auto utf16le = ConvertNativeTestText(utf8, "UTF-16LE", false, nullptr);
    if (utf16le.size() % 2 != 0) {
        throw std::runtime_error("UTF-16 conversion returned an odd byte count");
    }
    std::u16string result;
    result.reserve(utf16le.size() / 2);
    for (size_t i = 0; i < utf16le.size(); i += 2) {
        result.push_back(static_cast<char16_t>(
            static_cast<unsigned char>(utf16le[i]) |
            (static_cast<unsigned char>(utf16le[i + 1]) << 8)));
    }
    return result;
#endif
#endif
}

std::string ODBCTestUtils::ToNarrow(const SqlTString& s) {
    return std::string(s.begin(), s.end());
}

std::string ODBCTestUtils::Utf8ToNativeClient(const std::string& utf8,
                                             bool* usedDefault) {
    if (usedDefault != nullptr) {
        *usedDefault = false;
    }
    if (utf8.empty()) {
        return {};
    }
#ifdef _WIN32
    if (utf8.size() > static_cast<size_t>((std::numeric_limits<int>::max)())) {
        throw std::length_error("UTF-8 test value exceeds Windows conversion limit");
    }
    const int inputSize = static_cast<int>(utf8.size());
    const int wideSize = MultiByteToWideChar(
        CP_UTF8, MB_ERR_INVALID_CHARS, utf8.data(), inputSize, nullptr, 0);
    if (wideSize == 0) {
        throw std::runtime_error("MultiByteToWideChar sizing failed: " +
                                 std::to_string(GetLastError()));
    }
    std::wstring wide(wideSize, L'\0');
    if (MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, utf8.data(),
                           inputSize, wide.data(), wideSize) != wideSize) {
        throw std::runtime_error("MultiByteToWideChar conversion failed: " +
                                 std::to_string(GetLastError()));
    }
    const UINT codepage = GetACP();
    BOOL substituted = FALSE;
    BOOL* loss = codepage == CP_UTF8 ? nullptr : &substituted;
    const int byteSize = WideCharToMultiByte(
        codepage, 0, wide.data(), wideSize, nullptr, 0, nullptr, loss);
    if (byteSize == 0) {
        throw std::runtime_error("WideCharToMultiByte sizing failed: " +
                                 std::to_string(GetLastError()));
    }
    std::string result(byteSize, '\0');
    if (WideCharToMultiByte(codepage, 0, wide.data(), wideSize, result.data(),
                            byteSize, nullptr, loss) != byteSize) {
        throw std::runtime_error("WideCharToMultiByte conversion failed: " +
                                 std::to_string(GetLastError()));
    }
    if (usedDefault != nullptr) {
        *usedDefault = substituted != FALSE;
    }
    return result;
#else
    // No setlocale call: snapshot the active codeset once, like the driver.
    // The test runners normally leave LC_CTYPE=C, which the driver treats as UTF-8.
    const auto validated = ConvertNativeTestText(utf8, "UTF-8", false, nullptr);
    static const auto nativeEncoding = NativeCodeset();
    auto encoding = nativeEncoding;
    if (encoding == "UTF-8") {
        return validated;
    }
#if defined(__GLIBC__) || defined(__APPLE__)
    if (encoding != "UTF-32LE") {
        encoding += "//TRANSLIT";
    }
#endif
    return ConvertNativeTestText(validated, encoding, true, usedDefault);
#endif
}

std::string ODBCTestUtils::Utf8ToCodePage(const std::string& utf8, unsigned codePage,
                                          bool* usedDefault) {
    if (usedDefault != nullptr) {
        *usedDefault = false;
    }
#ifdef _WIN32
    if (utf8.size() > static_cast<size_t>((std::numeric_limits<int>::max)())) {
        throw std::length_error("UTF-8 test value exceeds Windows conversion limit");
    }
    const int inputSize = static_cast<int>(utf8.size());
    const int wideSize = MultiByteToWideChar(
        CP_UTF8, MB_ERR_INVALID_CHARS, utf8.data(), inputSize, nullptr, 0);
    if (wideSize == 0 && !utf8.empty()) {
        throw std::runtime_error("MultiByteToWideChar sizing failed: " +
                                 std::to_string(GetLastError()));
    }
    std::wstring wide(wideSize, L'\0');
    if (wideSize != 0 &&
        MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, utf8.data(), inputSize,
                            wide.data(), wideSize) != wideSize) {
        throw std::runtime_error("MultiByteToWideChar conversion failed: " +
                                 std::to_string(GetLastError()));
    }
    if (codePage == CP_UTF8) {
        return utf8;
    }
    BOOL substituted = FALSE;
    const int byteSize = WideCharToMultiByte(
        codePage, 0, wide.data(), wideSize, nullptr, 0, nullptr, &substituted);
    if (byteSize == 0 && wideSize != 0) {
        throw std::runtime_error("WideCharToMultiByte sizing failed: " +
                                 std::to_string(GetLastError()));
    }
    std::string result(byteSize, '\0');
    if (byteSize != 0 &&
        WideCharToMultiByte(codePage, 0, wide.data(), wideSize, result.data(),
                            byteSize, nullptr, &substituted) != byteSize) {
        throw std::runtime_error("WideCharToMultiByte conversion failed: " +
                                 std::to_string(GetLastError()));
    }
    if (usedDefault != nullptr) {
        *usedDefault = substituted != FALSE;
    }
    return result;
#else
    const auto validated = ConvertNativeTestText(utf8, "UTF-8", false, nullptr);
    if (codePage == 65001) {
        return validated;
    }
    return ConvertNativeTestText(validated, CodePageIconvName(codePage), true, usedDefault);
#endif
}

std::string ODBCTestUtils::ClientBytesToUtf8(const std::string& bytes, unsigned codePage) {
    if (bytes.empty()) {
        return {};
    }
#ifdef _WIN32
    if (bytes.size() > static_cast<size_t>((std::numeric_limits<int>::max)())) {
        throw std::length_error("client test value exceeds Windows conversion limit");
    }
    const int inputSize = static_cast<int>(bytes.size());
    const int wideSize = MultiByteToWideChar(
        codePage, MB_ERR_INVALID_CHARS, bytes.data(), inputSize, nullptr, 0);
    if (wideSize == 0) {
        throw std::runtime_error("MultiByteToWideChar sizing failed: " +
                                 std::to_string(GetLastError()));
    }
    std::wstring wide(wideSize, L'\0');
    if (MultiByteToWideChar(codePage, MB_ERR_INVALID_CHARS, bytes.data(), inputSize,
                           wide.data(), wideSize) != wideSize) {
        throw std::runtime_error("MultiByteToWideChar conversion failed: " +
                                 std::to_string(GetLastError()));
    }
    const int byteSize = WideCharToMultiByte(
        CP_UTF8, WC_ERR_INVALID_CHARS, wide.data(), wideSize, nullptr, 0, nullptr, nullptr);
    if (byteSize == 0) {
        throw std::runtime_error("WideCharToMultiByte sizing failed: " +
                                 std::to_string(GetLastError()));
    }
    std::string result(byteSize, '\0');
    if (WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, wide.data(), wideSize,
                           result.data(), byteSize, nullptr, nullptr) != byteSize) {
        throw std::runtime_error("WideCharToMultiByte conversion failed: " +
                                 std::to_string(GetLastError()));
    }
    return result;
#else
    static const auto nativeEncoding = NativeCodeset();
    const auto source = codePage == 0 ? nativeEncoding :
                        codePage == 65001 ? "UTF-8" : CodePageIconvName(codePage, false);
    return ConvertNativeTestText(bytes, "UTF-8", false, nullptr, source);
#endif
}

bool ODBCTestUtils::HasCodePageConverter(unsigned codePage) {
#ifdef _WIN32
    return IsValidCodePage(codePage) != FALSE;
#else
    if (codePage == 65001) {
        return true;
    }
    const iconv_t converter = iconv_open(CodePageIconvName(codePage).c_str(), "UTF-8");
    if (converter == reinterpret_cast<iconv_t>(-1)) {
        return false;
    }
    iconv_close(converter);
    return true;
#endif
}
