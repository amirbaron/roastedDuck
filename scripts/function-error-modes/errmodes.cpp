// Dumps the error mode of every scalar function overload in the catalog of C++ DuckDB 2.0.1, one line per
// overload: "<schema>\t<name>\t<parameter types>\t<varargs>\t<return type>\t<fallible|-|>", sorted. With
// "casts <file>" it instead reads "source\ttarget" pairs and prints BoundCastExpression::CastCanThrow for each.
#include "duckdb.hpp"
#include "duckdb/catalog/catalog.hpp"
#include "duckdb/catalog/catalog_entry/schema_catalog_entry.hpp"
#include "duckdb/catalog/catalog_entry/scalar_function_catalog_entry.hpp"
#include "duckdb/catalog/catalog_entry/aggregate_function_catalog_entry.hpp"
#include "duckdb/main/client_context.hpp"
#include "duckdb/planner/expression/bound_cast_expression.hpp"
#include "duckdb/parser/parser.hpp"
#include <algorithm>
#include <fstream>
#include <iostream>
#include <set>

using namespace duckdb;

template <class F>
static std::string Signature(const F &fun) {
	std::string params;
	const auto &sig = fun.GetSignature();
	for (idx_t i = 0; i < sig.GetParameterCount(); i++) {
		auto &p = sig.GetParameter(i);
		if (p.IsVariadic()) {
			continue;
		}
		if (!params.empty()) {
			params += ",";
		}
		params += p.GetType().ToString();
	}
	auto variadic = sig.GetArgs();
	if (!variadic) {
		variadic = sig.GetKwargs();
	}
	std::string varargs = variadic ? variadic->GetType().ToString() : "";
	return params + "\t" + varargs + "\t" + fun.GetReturnType().ToString();
}

int main(int argc, char **argv) {
	DuckDB db(nullptr);
	Connection con(db);
	con.Query("LOAD json");
	con.Query("LOAD icu");
	auto &ctx = *con.context;
	if (argc > 2 && std::string(argv[1]) == "casts") {
		std::ifstream in(argv[2]);
		std::string line;
		ctx.RunFunctionInTransaction([&]() {
			while (std::getline(in, line)) {
				auto tab = line.find('\t');
				if (tab == std::string::npos) {
					continue;
				}
				auto source = TransformStringToLogicalType(line.substr(0, tab), ctx);
				auto target = TransformStringToLogicalType(line.substr(tab + 1), ctx);
				bool can_throw = BoundCastExpression::CastCanThrow(source, target, false);
				std::cout << line << "\t" << (can_throw ? "throws" : "-") << "\n";
			}
		});
		return 0;
	}
	std::set<std::string> lines;
	ctx.RunFunctionInTransaction([&]() {
		auto schemas = Catalog::GetAllSchemas(ctx);
		for (auto &schema_ref : schemas) {
			auto &schema = schema_ref.get();
			schema.Scan(ctx, CatalogType::SCALAR_FUNCTION_ENTRY, [&](CatalogEntry &entry) {
				if (entry.type != CatalogType::SCALAR_FUNCTION_ENTRY) {
					return;
				}
				auto &f = entry.Cast<ScalarFunctionCatalogEntry>();
				for (idx_t i = 0; i < f.functions.Size(); i++) {
					auto fun = f.functions.GetFunctionByOffset(i);
					bool fallible = fun->GetErrorMode() == FunctionErrors::CAN_THROW_RUNTIME_ERROR;
					lines.insert("scalar\t" + schema.name + "\t" + f.name + "\t" + Signature(*fun) + "\t" +
					             (fallible ? "fallible" : "-"));
				}
			});
			schema.Scan(ctx, CatalogType::AGGREGATE_FUNCTION_ENTRY, [&](CatalogEntry &entry) {
				if (entry.type != CatalogType::AGGREGATE_FUNCTION_ENTRY) {
					return;
				}
				auto &f = entry.Cast<AggregateFunctionCatalogEntry>();
				for (idx_t i = 0; i < f.functions.Size(); i++) {
					auto fun = f.functions.GetFunctionByOffset(i);
					bool fallible = fun->GetErrorMode() == FunctionErrors::CAN_THROW_RUNTIME_ERROR;
					lines.insert("aggregate\t" + schema.name + "\t" + f.name + "\t" + Signature(*fun) + "\t" +
					             (fallible ? "fallible" : "-"));
				}
			});
		}
	});
	for (auto &l : lines) {
		std::cout << l << "\n";
	}
	return 0;
}
