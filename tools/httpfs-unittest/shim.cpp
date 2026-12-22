// What `shim.hpp` declares.
#include "shim.hpp"

#include <regex>

namespace duckdb {

static string RdMatch(const string &text, const char *pattern) {
	std::smatch match;
	return std::regex_search(text, match, std::regex(pattern, std::regex::icase)) ? match[1].str() : string();
}

static string RdReplace(const string &text, const char *pattern, const char *replacement) {
	return std::regex_replace(text, std::regex(pattern, std::regex::icase), replacement);
}

string RdTranslate(RdRefreshes &refreshes, string sql, bool &records) {
	if (sql.find("httpfs_refresh_test,") == string::npos) {
		return sql;
	}
	auto refresh = RdMatch(sql, R"(REFRESH_INFO\s+MAP\s*\{([^}]*)\})");
	{
		lock_guard<mutex> guard(refreshes.lock);
		refreshes.test_id = RdMatch(sql, R"(\bTEST_ID\s+'([^']*)')");
		refreshes.fresh_key = RdMatch(refresh, R"('KEY_ID'\s*:\s*'([^']*)')");
	}
	records = true;
	sql = RdReplace(sql, R"(PROVIDER\s+httpfs_refresh_test)", "PROVIDER config");
	sql = RdReplace(sql, R"(,\s*'TEST_ID'\s*:\s*'[^']*')", "");
	sql = RdReplace(sql, R"(,\s*TEST_ID\s+'[^']*')", "");
	sql = RdReplace(sql, R"('TEST_EXTRA_HEADER_NAME'\s*:\s*'([^']*)'\s*,\s*'TEST_EXTRA_HEADER_VALUE'\s*:\s*'([^']*)')",
	                "'EXTRA_HTTP_HEADERS': '{$1=$2}'");
	return RdReplace(sql, R"(TEST_EXTRA_HEADER_NAME\s+('[^']*')\s*,\s*TEST_EXTRA_HEADER_VALUE\s+('[^']*'))",
	                 "EXTRA_HTTP_HEADERS MAP {$1: $2}");
}

} // namespace duckdb
