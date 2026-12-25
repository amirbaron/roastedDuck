// Development oracle for DuckDB 2.0.1's logical-plan wire format.
// One SQL statement per line. Round-trip each before printing its binary encoding.
#include "duckdb.hpp"
#include "duckdb/common/serializer/binary_deserializer.hpp"
#include "duckdb/common/serializer/binary_serializer.hpp"
#include "duckdb/common/serializer/memory_stream.hpp"
#include "duckdb/planner/planner.hpp"
#include "duckdb/optimizer/optimizer.hpp"
#include <iostream>

int main(int argc, char **argv) {
    const bool optimize = argc == 2 && std::string(argv[1]) == "--optimize";
    if (argc != 1 && !optimize) {
        std::cerr << "usage: reference [--optimize]\n";
        return 2;
    }
    using namespace duckdb;
    DuckDB db(nullptr);
    Connection con(db);
    std::string sql;
    while (std::getline(std::cin, sql)) {
        try {
            auto statements = con.ExtractStatements(sql);
            if (statements.size() != 1) {
                throw std::runtime_error("expected one statement");
            }
            con.BeginTransaction();
            Planner planner(*con.context);
            planner.CreatePlan(std::move(statements[0]));
            if (optimize) {
                Optimizer optimizer(*planner.binder, *con.context);
                planner.plan = optimizer.Optimize(std::move(planner.plan));
            }
            MemoryStream stream;
            SerializationOptions options;
            options.storage_compatibility = StorageCompatibility::Latest();
            BinarySerializer::Serialize(*planner.plan, stream, options);
            const auto size = stream.GetPosition();
            stream.Rewind();
            bound_parameter_map_t parameters;
            auto plan = BinaryDeserializer::Deserialize<LogicalOperator>(stream, *con.context, parameters);
            if (!plan || stream.GetPosition() != size) {
                throw std::runtime_error("incomplete deserialization");
            }
            plan->ResolveOperatorTypes();
            con.Rollback();
            constexpr char hex[] = "0123456789abcdef";
            for (idx_t i = 0; i < size; i++) {
                auto byte = stream.GetData()[i];
                std::cout << hex[byte >> 4] << hex[byte & 15];
            }
            std::cout << '\n';
        } catch (const std::exception &error) {
            std::cerr << sql << "\n" << error.what() << "\n";
            return 1;
        }
    }
}
