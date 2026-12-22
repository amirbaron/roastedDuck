// The frozen C++ records of roastedDuck's native tests, written by DuckDB 2.0.1 itself.
//
// Built against a DuckDB 2.0.1 source tree and its release build, with the `legacy_parser`
// extension compiled in (`build.sh`); `regenerate.sh` runs every mode and writes the
// `*_2.0.1.tsv` files. Each mode reads the inputs of its records (one per line, the
// columns of the previous records that hold them) on stdin and writes the records on stdout:
//
//   cast-names           kind, name  raw STRUCT/UNION member names through casts
//   current-query        query       `current_query()` of a query, or its error
//   aggregate-identity   name, sql   values, column names and JSON plan of aggregates
//   select legacy|peg    kind, query binary wire (v0.10.2) and SQL of one SELECT, or the error
//   statements           kind, query wire (v0.10.2) and source of a SELECT/CREATE/ALTER/COPY
//   dml-names            kind, name  INSERT rendering, JOIN USING and COPY wires (v1.5.0)
//   json-serialize-sql   query       `json_serialize_sql` with the legacy parser (v0.10.2)
//   error-metadata       0|1, name   JSON of an exception with extra info, 1: and a location
//   unbound-show-names   mode, name  wire and SQL of unbound types and SHOW ... FROM; the mode
//                                    is legacy|latest (v0.10.2, v1.5.0) / what is named
//   json-copy            type, name  what COPY ... (FORMAT json) writes for one named column
//
// Byte strings are lowercase hex. Parse errors are the exception's JSON (`what()`),
// other errors `ErrorData::Message()`.

#include "duckdb.hpp"
#include "duckdb/common/error_data.hpp"
#include "duckdb/common/exception/binder_exception.hpp"
#include "duckdb/common/exception/parser_exception.hpp"
#include "duckdb/common/serializer/binary_serializer.hpp"
#include "duckdb/common/serializer/memory_stream.hpp"
#include "duckdb/common/storage_compatibility.hpp"
#include "duckdb/function/cast/cast_function_set.hpp"
#include "duckdb/main/client_context.hpp"
#include "duckdb/parser/expression/constant_expression.hpp"
#include "duckdb/parser/expression/type_expression.hpp"
#include "duckdb/parser/parser.hpp"
#include "duckdb/parser/parsed_data/copy_info.hpp"
#include "duckdb/parser/query_node/insert_query_node.hpp"
#include "duckdb/parser/query_node/select_node.hpp"
#include "duckdb/parser/statement/alter_statement.hpp"
#include "duckdb/parser/statement/copy_statement.hpp"
#include "duckdb/parser/statement/create_statement.hpp"
#include "duckdb/parser/statement/insert_statement.hpp"
#include "duckdb/parser/statement/select_statement.hpp"
#include "duckdb/parser/tableref/joinref.hpp"
#include "duckdb/parser/tableref/showref.hpp"
#include "duckdb/parser/transformer.hpp"
#include "legacy_parser_extension.hpp"
#include "postgres_parser.hpp"

#include <fstream>
#include <iostream>
#include <sstream>
#include <string>
#include <vector>

using namespace duckdb;

namespace {

string Hex(const string &bytes) {
	static const char *digits = "0123456789abcdef";
	string result;
	result.reserve(bytes.size() * 2);
	for (unsigned char byte : bytes) {
		result += digits[byte >> 4];
		result += digits[byte & 15];
	}
	return result;
}

string Unhex(const string &hex) {
	if (hex.size() % 2 != 0) {
		throw std::runtime_error("odd hex input");
	}
	string result;
	for (size_t i = 0; i < hex.size(); i += 2) {
		result += static_cast<char>(std::stoi(hex.substr(i, 2), nullptr, 16));
	}
	return result;
}

vector<string> Fields(const string &line) {
	vector<string> fields;
	size_t start = 0;
	while (true) {
		auto tab = line.find('\t', start);
		fields.push_back(line.substr(start, tab == string::npos ? string::npos : tab - start));
		if (tab == string::npos) {
			return fields;
		}
		start = tab + 1;
	}
}

//! `value` as property 100 ("payload") of a binary object written for `version`.
template <class T>
string Wire(const T &value, const string &version, const vector<string> *parsed_names = nullptr) {
	SerializationOptions options;
	options.storage_compatibility = StorageCompatibility::FromString(version);
	MemoryStream stream;
	BinarySerializer serializer(stream, options);
	serializer.Begin();
	serializer.WriteProperty(100, "payload", value);
	if (parsed_names) {
		serializer.WriteProperty(101, "parsed_names", *parsed_names);
	}
	serializer.End();
	return string(const_char_ptr_cast(stream.GetData()), stream.GetPosition());
}

//! The rows of a result.
vector<vector<Value>> Rows(QueryResult &result) {
	vector<vector<Value>> rows;
	while (auto chunk = result.Fetch()) {
		if (chunk->size() == 0) {
			break;
		}
		for (idx_t row = 0; row < chunk->size(); row++) {
			vector<Value> values;
			for (idx_t column = 0; column < chunk->ColumnCount(); column++) {
				values.push_back(chunk->GetValue(column, row));
			}
			rows.push_back(std::move(values));
		}
	}
	return rows;
}

//! The result of `sql`, which must succeed.
unique_ptr<QueryResult> Run(Connection &con, const string &sql) {
	auto result = con.Query(sql);
	if (result->HasError()) {
		result->ThrowError();
	}
	return result;
}

//! DuckDB 2.0.1's `legacy_parser` extension (`LegacyParse`, STRICT_OVERRIDE): the 1.5 grammar and
//! transformer, with the statements' locations and query texts it sets.
vector<unique_ptr<SQLStatement>> LegacyParse(const string &query_p) {
	string query = query_p;
	{
		string stripped;
		if (Parser::StripUnicodeSpaces(query, stripped)) {
			query = std::move(stripped);
		}
	}
	auto options = ParserOptions::Builtin();
	PostgresParser::SetPreserveIdentifierCase(options.identifier_case_mode != IdentifierCaseMode::LOWERCASE);
	vector<unique_ptr<SQLStatement>> statements;
	PostgresParser parser;
	parser.Parse(query);
	if (!parser.success) {
		optional_idx location;
		if (parser.error_location > 0) {
			location = NumericCast<idx_t>(parser.error_location - 1);
		}
		throw ParserException::SyntaxError(query, parser.error_message, location);
	}
	if (parser.parse_tree) {
		Transformer transformer(options);
		transformer.TransformParseTree(parser.parse_tree, statements);
	}
	if (!statements.empty()) {
		for (idx_t i = 0; i + 1 < statements.size(); i++) {
			auto start = statements[i]->stmt_location.offset;
			statements[i]->stmt_location = QueryLocation(start, statements[i + 1]->stmt_location.offset - start);
		}
		auto last_start = statements.back()->stmt_location.offset;
		statements.back()->stmt_location = QueryLocation(last_start, query.size() - last_start);
		for (auto &statement : statements) {
			statement->query = query.substr(statement->stmt_location.offset, statement->stmt_location.length);
			statement->stmt_location = QueryLocation(0, statement->query.size());
			if (statement->type == StatementType::CREATE_STATEMENT) {
				statement->Cast<CreateStatement>().info->sql = statement->query;
			}
		}
	}
	return statements;
}

vector<unique_ptr<SQLStatement>> PegParse(const string &query) {
	auto parser = Parser::GetBuiltinParser();
	parser.ParseQuery(query);
	return std::move(parser.statements);
}

//! `cast-names`: casts between STRUCTs and UNIONs whose member names are raw bytes: same-name
//! members of different counts (0), a renamed UNION member (1), and value casts of a STRUCT to
//! INTEGER (2), of a VARCHAR to a STRUCT (3) and of a VARIANT to a STRUCT (4).
int CastNames() {
	string line;
	while (std::getline(std::cin, line)) {
		auto fields = Fields(line);
		auto kind = std::stoi(fields[0]);
		auto name = Unhex(fields[1]);
		string outcome;
		try {
			if (kind == 0 || kind == 1) {
				LogicalType source;
				LogicalType target;
				if (kind == 0) {
					source = LogicalType::STRUCT({{Identifier(name), LogicalType::INTEGER}});
					target = LogicalType::STRUCT(
					    {{Identifier(name), LogicalType::INTEGER}, {Identifier(name), LogicalType::INTEGER}});
				} else {
					source = LogicalType::UNION({{Identifier(name), LogicalType::INTEGER}});
					target = LogicalType::UNION({{Identifier(name + "_other"), LogicalType::INTEGER}});
				}
				CastFunctionSet set;
				GetCastFunctionInput input;
				set.GetCastFunction(source, target, input);
				outcome = "OK";
			} else {
				Value value;
				LogicalType target;
				if (kind == 2) {
					value = Value::STRUCT({{Identifier(name), Value::INTEGER(42)}});
					target = LogicalType::INTEGER;
				} else if (kind == 3) {
					value = Value("not_a_struct");
					target = LogicalType::STRUCT({{Identifier(name), LogicalType::INTEGER}});
				} else {
					value = Value::STRUCT({{"existing", Value::INTEGER(42)}}).DefaultCastAs(LogicalType::VARIANT());
					target = LogicalType::STRUCT({{Identifier(name), LogicalType::INTEGER}});
				}
				outcome = "OK:" + Hex(value.DefaultCastAs(target).ToSQLString());
			}
		} catch (std::exception &ex) {
			outcome = Hex(ErrorData(ex).Message());
		}
		std::cout << kind << '\t' << Hex(name) << '\t' << outcome << '\n';
	}
	return 0;
}

//! `current-query`: `current_query()` run as the query, or the error the query gives.
int CurrentQuery() {
	DuckDB db(nullptr);
	Connection con(db);
	string line;
	while (std::getline(std::cin, line)) {
		auto query = Unhex(Fields(line)[0]);
		auto result = con.Query(query);
		string outcome;
		if (result->HasError()) {
			try {
				result->GetErrorObject().Throw();
			} catch (std::exception &ex) {
				outcome = "ERR:" + Hex(ex.what());
			}
		} else {
			outcome = "OK:" + Hex(Rows(*result)[0][0].GetValue<string>());
		}
		std::cout << Hex(query) << '\t' << outcome << '\n';
	}
	return 0;
}

//! `aggregate-identity`: with the legacy parser, the values (NULL as NUL, columns joined by
//! 0x1f, rows by 0x1e), the column names and the canonical JSON plan of each query.
int AggregateIdentity() {
	DuckDB db(nullptr);
	db.LoadStaticExtension<LegacyParserExtension>();
	Connection con(db);
	Run(con, "SET enable_legacy_parser = true");
	Run(con, "CREATE TABLE src AS SELECT i%3 AS g,i AS v FROM range(20)r(i)");
	string line;
	while (std::getline(std::cin, line)) {
		auto fields = Fields(line);
		auto &name = fields[0];
		auto &sql = fields[1];
		auto result = Run(con, sql);
		string rows;
		auto values = Rows(*result);
		for (idx_t row = 0; row < values.size(); row++) {
			if (row > 0) {
				rows += '\x1e';
			}
			for (idx_t column = 0; column < values[row].size(); column++) {
				if (column > 0) {
					rows += '\x1f';
				}
				auto &value = values[row][column];
				rows += value.IsNull() ? string("\0", 1) : value.ToString();
			}
		}
		string names;
		for (idx_t column = 0; column < result->ColumnCount(); column++) {
			if (column > 0) {
				names += '\x1f';
			}
			names += result->ColumnName(column).GetIdentifierName();
		}
		auto plan = Rows(*Run(con, "EXPLAIN(FORMAT JSON)" + sql))[0][1].ToString();
		auto canonical =
		    Rows(*Run(con, "SELECT json('" + StringUtil::Replace(plan, "'", "''") + "')"))[0][0].ToString();
		std::cout << name << '\t' << sql << '\t' << canonical << '\t' << rows << '\t' << names << '\n';
	}
	return 0;
}

//! `json-serialize-sql`: `json_serialize_sql` of each statement with the legacy parser, in a
//! database whose storage compatibility is v0.10.2 (what the function serializes for).
int JsonSerializeSql() {
	DBConfig config;
	config.options.storage_compatibility = StorageCompatibility::FromString("v0.10.2");
	DuckDB db(nullptr, &config);
	db.LoadStaticExtension<LegacyParserExtension>();
	Connection con(db);
	Run(con, "SET enable_legacy_parser = true");
	auto serialize = con.Prepare("SELECT json_serialize_sql($1::VARCHAR)");
	if (serialize->HasError()) {
		throw std::runtime_error(serialize->GetError());
	}
	string line;
	while (std::getline(std::cin, line)) {
		auto sql = Unhex(Fields(line)[0]);
		auto result = serialize->Execute(Value(sql));
		if (result->HasError()) {
			result->ThrowError();
		}
		std::cout << Hex(sql) << '\t' << Rows(*result)[0][0].GetValue<string>() << '\n';
	}
	return 0;
}

//! `select legacy|peg`: one SELECT's binary wire at v0.10.2 and its SQL, or the parse error.
int Select(bool legacy) {
	string line;
	while (std::getline(std::cin, line)) {
		auto fields = Fields(line);
		auto query = Unhex(fields[1]);
		std::cout << fields[0] << '\t' << fields[1] << '\t';
		try {
			auto statements = legacy ? LegacyParse(query) : PegParse(query);
			if (statements.size() != 1 || statements[0]->type != StatementType::SELECT_STATEMENT) {
				throw std::runtime_error("expected one SELECT: " + query);
			}
			auto &select = statements[0]->Cast<SelectStatement>();
			unique_ptr<SelectStatement> owned(static_cast<SelectStatement *>(statements[0].release()));
			std::cout << Hex(Wire(owned, "v0.10.2")) << '\t' << Hex(select.ToString()) << '\n';
		} catch (Exception &ex) {
			std::cout << "ERROR\t" << Hex(ex.what()) << '\n';
		}
	}
	return 0;
}

//! `statements`: with the legacy parser, the wire at v0.10.2 and the source text of a SELECT,
//! CREATE, ALTER or COPY (with the COPY's parsed option names), the statement count of several
//! statements, or the parse error.
int Statements() {
	string line;
	while (std::getline(std::cin, line)) {
		auto fields = Fields(line);
		auto query = Unhex(fields[1]);
		vector<unique_ptr<SQLStatement>> statements;
		try {
			statements = LegacyParse(query);
		} catch (Exception &ex) {
			std::cout << "error\t" << fields[1] << '\t' << Hex(ex.what()) << '\n';
			continue;
		}
		if (statements.size() != 1) {
			std::cout << "count\t" << fields[1] << '\t' << statements.size() << '\n';
			continue;
		}
		auto &statement = *statements[0];
		string kind;
		string wire;
		switch (statement.type) {
		case StatementType::SELECT_STATEMENT: {
			kind = "select";
			unique_ptr<SelectStatement> owned(static_cast<SelectStatement *>(statement.Copy().release()));
			wire = Wire(owned, "v0.10.2");
			break;
		}
		case StatementType::CREATE_STATEMENT:
			kind = "create";
			wire = Wire(statement.Cast<CreateStatement>().info, "v0.10.2");
			break;
		case StatementType::ALTER_STATEMENT: {
			kind = "alter";
			unique_ptr<ParseInfo> info = statement.Cast<AlterStatement>().info->Copy();
			wire = Wire(info, "v0.10.2");
			break;
		}
		case StatementType::COPY_STATEMENT: {
			kind = "copy";
			auto &copy = *statement.Cast<CopyStatement>().info;
			vector<string> names;
			for (auto &option : copy.parsed_options) {
				names.push_back(option.first.GetIdentifierName());
			}
			unique_ptr<ParseInfo> info = copy.Copy();
			wire = Wire(info, "v0.10.2", &names);
			break;
		}
		default:
			throw std::runtime_error("unexpected statement: " + query);
		}
		std::cout << kind << '\t' << fields[1] << '\t' << Hex(wire) << '\t' << Hex(statement.query) << '\n';
	}
	return 0;
}

//! `dml-names`: an INSERT whose names are all the raw name (its rendering), a JOIN USING the
//! name and a COPY of it (their wires at v1.5.0 and renderings).
int DmlNames() {
	string line;
	while (std::getline(std::cin, line)) {
		auto fields = Fields(line);
		auto &kind = fields[0];
		auto name = Unhex(fields[1]);
		Identifier id(name);
		string wire = "-";
		string rendering;
		if (kind == "insert") {
			auto statements = LegacyParse("INSERT INTO t (x) VALUES (1) ON CONFLICT(x) DO UPDATE SET x = 2");
			auto &insert = statements[0]->Cast<InsertStatement>();
			auto &node = *insert.node;
			node.SetQualifiedName(id, id, id);
			node.columns = {id};
			if (node.table_ref) {
				node.table_ref->alias = id;
			}
			node.on_conflict_info->indexed_columns = {id};
			node.on_conflict_info->set_info->columns = {id};
			rendering = insert.ToString();
		} else if (kind == "join") {
			auto statements = LegacyParse("SELECT * FROM t INNER JOIN u USING (x)");
			auto &select = statements[0]->Cast<SelectStatement>();
			auto &join = select.node->Cast<SelectNode>().from_table->Cast<JoinRef>();
			join.using_columns = {id};
			rendering = select.ToString();
			unique_ptr<SelectStatement> owned(static_cast<SelectStatement *>(statements[0].release()));
			wire = Wire(owned, "v1.5.0");
		} else if (kind == "copy") {
			auto info = make_uniq<CopyInfo>();
			info->SetQualifiedName(id, id, id);
			info->select_list = {id};
			info->is_from = false;
			info->format = "csv";
			info->file_path = "out.csv";
			rendering = info->Table().GetIdentifierName();
			unique_ptr<ParseInfo> parse_info = std::move(info);
			wire = Wire(parse_info, "v1.5.0");
		} else {
			throw std::runtime_error("unknown dml-names kind " + kind);
		}
		std::cout << kind << '\t' << fields[1] << '\t' << (wire == "-" ? wire : Hex(wire)) << '\t' << Hex(rendering)
		          << '\n';
	}
	return 0;
}

//! `error-metadata`: a binder exception naming something, with a source location or not.
int ErrorMetadata() {
	string line;
	while (std::getline(std::cin, line)) {
		auto fields = Fields(line);
		auto extra_info = Exception::InitializeExtraInfo(fields[0] == "1" ? QueryLocation(7, 3) : QueryLocation());
		extra_info["name"] = Unhex(fields[1]);
		std::cout << fields[0] << '\t' << fields[1] << '\t' << Hex(BinderException(extra_info, "m").what()) << '\n';
	}
	return 0;
}

//! `unbound-show-names`: a type or a SHOW ... FROM with one of its names raw. The `bind-`
//! modes write the type that binding the unbound one by default gives.
int UnboundShowNames() {
	auto type_expression = [](QualifiedName name, vector<unique_ptr<ParsedExpression>> children) {
		return unique_ptr<ParsedExpression>(make_uniq<TypeExpression>(std::move(name), std::move(children)));
	};
	string line;
	while (std::getline(std::cin, line)) {
		auto fields = Fields(line);
		auto slash = fields[0].find('/');
		string version = fields[0].substr(0, slash) == "latest" ? "v1.5.0" : "v0.10.2";
		auto mode = fields[0].substr(slash + 1);
		Identifier name(Unhex(fields[1]));
		string wire, status = "ok", rendering;
		try {
			if (StringUtil::StartsWith(mode, "show-")) {
				auto show = make_uniq<ShowRef>();
				show->show_type = ShowType::SHOW_FROM;
				show->SetQualifiedName(mode == "show-catalog" ? name : Identifier("c"),
				                       mode == "show-schema" ? name : Identifier("s"),
				                       mode == "show-table" ? name : Identifier("t"));
				unique_ptr<TableRef> table = std::move(show);
				wire = Wire(table, version);
				rendering = table->ToString();
			} else {
				QualifiedName type_name(mode == "catalog" ? name : Identifier(), mode == "schema" ? name : Identifier(),
				                        mode == "name" ? name : Identifier("custom"));
				vector<unique_ptr<ParsedExpression>> children;
				if (mode == "enum" || mode == "bind-enum") {
					type_name = QualifiedName(Identifier("ENUM"));
					children.push_back(make_uniq<ConstantExpression>(Literal::String("x")));
				} else if (mode == "field" || mode == "bind-mix") {
					type_name = QualifiedName(Identifier("STRUCT"));
					children.push_back(type_expression(Identifier("INTEGER"), {}));
				}
				if (!children.empty()) {
					children[0]->SetAlias(name);
				}
				if (mode == "bind-mix") {
					children.push_back(type_expression(Identifier("VARCHAR"), {}));
					children[1]->SetAlias("b");
				}
				auto type = LogicalType::UNBOUND(type_expression(std::move(type_name), std::move(children)));
				if (StringUtil::StartsWith(mode, "bind-")) {
					type = UnboundType::TryDefaultBind(type);
				}
				wire = Wire(type, version);
				rendering = type.ToString();
			}
		} catch (std::exception &ex) {
			wire = "";
			status = "error";
			rendering = ErrorData(ex).RawMessage();
		}
		std::cout << fields[0] << '\t' << fields[1] << '\t' << Hex(wire) << '\t' << status << '\t' << Hex(rendering)
		          << '\n';
	}
	return 0;
}

//! `json-copy`: the file that a JSON COPY of one column with the raw name writes, or its
//! error.
int JsonCopy() {
	DuckDB db(nullptr);
	Connection con(db);
	// Written in the working directory, and removed.
	const string path = "json-copy-record.json";
	string line;
	while (std::getline(std::cin, line)) {
		auto fields = Fields(line);
		string value = fields[0] == "integer" ? "1"
		               : fields[0] == "date"  ? "DATE '2020-01-02'"
		                                      : "TIMESTAMP '2020-01-02 03:04:05'";
		auto name = StringUtil::Replace(Unhex(fields[1]), "\"", "\"\"");
		auto result = con.Query("COPY (SELECT " + value + " AS \"" + name + "\") TO '" + path +
		                        "' (FORMAT json, DATEFORMAT '%Y''%m', TIMESTAMPFORMAT '%d''%H')");
		string outcome;
		if (result->HasError()) {
			// Without the excerpt of the query, which names the file.
			auto message = result->GetErrorObject().RawMessage();
			outcome = "ERR:" + Hex(message.substr(0, message.find("\n\nLINE ")));
		} else {
			std::ifstream file(path, std::ios::binary);
			std::stringstream content;
			content << file.rdbuf();
			outcome = "OK:" + Hex(content.str());
			std::remove(path.c_str());
		}
		std::cout << fields[0] << '\t' << fields[1] << '\t' << outcome << '\n';
	}
	return 0;
}

} // namespace

int main(int argc, char **argv) {
	if (argc < 2) {
		std::cerr << "usage: records cast-names|current-query|aggregate-identity|select legacy|peg|statements|"
		             "dml-names|json-serialize-sql|error-metadata|unbound-show-names|json-copy\n";
		return 2;
	}
	string mode = argv[1];
	try {
		if (mode == "cast-names") {
			return CastNames();
		}
		if (mode == "current-query") {
			return CurrentQuery();
		}
		if (mode == "aggregate-identity") {
			return AggregateIdentity();
		}
		if (mode == "select" && argc == 3) {
			return Select(string(argv[2]) == "legacy");
		}
		if (mode == "statements") {
			return Statements();
		}
		if (mode == "dml-names") {
			return DmlNames();
		}
		if (mode == "json-serialize-sql") {
			return JsonSerializeSql();
		}
		if (mode == "error-metadata") {
			return ErrorMetadata();
		}
		if (mode == "unbound-show-names") {
			return UnboundShowNames();
		}
		if (mode == "json-copy") {
			return JsonCopy();
		}
	} catch (std::exception &ex) {
		std::cerr << mode << ": " << ErrorData(ex).Message() << '\n';
		return 1;
	}
	std::cerr << "unknown mode " << mode << '\n';
	return 2;
}
