// Same polling deadline as DuckDB's test/include/result_wait_helpers.hpp.
// Its other helpers require a private C++ Connection.
#pragma once

#include <chrono>
#include <thread>

namespace duckdb {
struct Deadline {
	std::chrono::steady_clock::time_point expiry = std::chrono::steady_clock::now() + std::chrono::seconds(60);

	bool Passed() const {
		return std::chrono::steady_clock::now() >= expiry;
	}
};
} // namespace duckdb
