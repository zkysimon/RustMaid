#ifndef Py_LIMITED_API
#define Py_LIMITED_API 0x030A0000
#endif
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include "runtime.h"
#include "watchdog.h"

#include <algorithm>
#include <memory>
#include <new>
#include <stdexcept>
#include <string>
#include <unordered_map>
#include <utility>
#include <vector>

namespace {

struct Decref {
    void operator()(PyObject* obj) const noexcept { Py_DECREF(obj); }
};
using Ref = std::unique_ptr<PyObject, Decref>;

struct PythonError {};

Ref checked(PyObject* obj) {
    if (!obj) throw PythonError{};
    return Ref(obj);
}

// No C++ exception may cross a CPython entry point. PythonError preserves the
// original exception (including exceptions raised by an input iterator).
template <class F>
PyObject* python_call(F&& operation) noexcept {
    try {
        return operation();
    } catch (const PythonError&) {
        return nullptr;
    } catch (const std::bad_alloc&) {
        return PyErr_NoMemory();
    } catch (const std::length_error& error) {
        PyErr_SetString(PyExc_OverflowError, error.what());
    } catch (const std::exception& error) {
        PyErr_SetString(PyExc_RuntimeError, error.what());
    } catch (...) {
        PyErr_SetString(PyExc_RuntimeError, "unexpected native router error");
    }
    return nullptr;
}

Py_ssize_t length(PyObject* value) {
    const auto size = PyUnicode_GetLength(value);
    if (size < 0) throw PythonError{};
    return size;
}

char32_t character(PyObject* value, Py_ssize_t pos) {
    const Py_UCS4 cp = PyUnicode_ReadChar(value, pos);
    if (cp == static_cast<Py_UCS4>(-1)) throw PythonError{};
    return static_cast<char32_t>(cp);
}

std::u32string codepoints(PyObject* value) {
    const auto size = length(value);
    std::u32string result;
    result.reserve(static_cast<size_t>(size));
    for (Py_ssize_t i = 0; i < size; ++i) result.push_back(character(value, i));
    return result;
}

// Under Python re.IGNORECASE these four non-ASCII characters can match
// ASCII letters. Multi-character Unicode casefold expansions cannot.
char32_t fold_ascii_equivalent(char32_t cp) {
    if (cp >= U'A' && cp <= U'Z') return cp + (U'a' - U'A');
    switch (cp) {
        case U'\u0130':
        case U'\u0131': return U'i';
        case U'\u017f': return U's';
        case U'\u212a': return U'k';
        default: return cp;
    }
}

// Only index a sequence of plain ASCII command components, separated by
// single spaces. All other names may be regex aliases and pass unfiltered.
std::string literal_command(PyObject* command) {
    const auto size = length(command);
    std::string key;
    for (Py_ssize_t i = 0; i < size; ++i) {
        const auto cp = character(command, i);
        if (cp == U' ') {
            if (i == 0 || i == size - 1 || key.back() == ' ') return {};
        } else if (!((cp >= U'a' && cp <= U'z') || (cp >= U'A' && cp <= U'Z') ||
                     (cp >= U'0' && cp <= U'9') || cp == U'_' || cp == U'-')) {
            return {};
        }
        key.push_back(static_cast<char>(fold_ascii_equivalent(cp)));
    }
    return key;
}

enum class Sdk { any, pyro, modify };

Sdk sdk_of(PyObject* sdk) {
    if (PyUnicode_CompareWithASCIIString(sdk, "pyro") == 0 ||
        PyUnicode_CompareWithASCIIString(sdk, "pyrogram") == 0) return Sdk::pyro;
    if (PyUnicode_CompareWithASCIIString(sdk, "modify") == 0 ||
        PyUnicode_CompareWithASCIIString(sdk, "telethon") == 0) return Sdk::modify;
    return Sdk::any;
}

struct PrefixSet {
    std::u32string characters;
    Ref unicode_match;
};

// The common prefix sets need only a native character lookup. For arbitrary
// Unicode prefixes, use CPython's own case equivalences (e.g. sigma variants)
// when direct membership misses. Construct at most one regex per distinct set.
Ref unicode_prefix_matcher(PyObject* original, const std::u32string& chars) {
    if (std::none_of(chars.begin(), chars.end(), [](char32_t cp) {
            return cp > 127 && cp != U'\uff0c';
        })) return {};
    auto re = checked(PyImport_ImportModule("re"));
    auto exact = checked(PyUnicode_FromObject(original));
    auto escaped = checked(PyObject_CallMethod(re.get(), "escape", "O", exact.get()));
    auto pattern = checked(PyUnicode_FromFormat("(?i)[%U]", escaped.get()));
    auto compiled = checked(PyObject_CallMethod(re.get(), "compile", "O", pattern.get()));
    return checked(PyObject_GetAttrString(compiled.get(), "fullmatch"));
}

struct MatchText {
    PyObject* text;
    Py_ssize_t size;
    Py_ssize_t start = 1;
    Sdk qualified = Sdk::any;
    char32_t prefix = 0;
    Ref prefix_object;

    explicit MatchText(PyObject* value) : text(value), size(length(value)) {
        if (size == 0) return;
        prefix = fold_ascii_equivalent(character(text, 0));
        if (prefix != U'/') return;
        if (starts_with("pyro:", 5)) {
            start += 5;
            qualified = Sdk::pyro;
        } else if (starts_with("modify:", 7)) {
            start += 7;
            qualified = Sdk::modify;
        }
    }

    bool starts_with(const char* token, Py_ssize_t count) const {
        if (size - start < count) return false;
        for (Py_ssize_t i = 0; i < count; ++i) {
            if (fold_ascii_equivalent(character(text, start + i)) !=
                static_cast<char32_t>(token[i])) return false;
        }
        return true;
    }

    bool accepts(const PrefixSet& prefixes) {
        if (std::binary_search(prefixes.characters.begin(), prefixes.characters.end(),
                               prefix)) return true;
        if (!prefixes.unicode_match || prefix < 128) return false;
        if (!prefix_object) prefix_object = checked(PyUnicode_Substring(text, 0, 1));
        auto match = checked(PyObject_CallFunctionObjArgs(
            prefixes.unicode_match.get(), prefix_object.get(), nullptr));
        return match.get() != Py_None;
    }

    bool boundary(Py_ssize_t next) const {
        if (next == size) return true;
        const auto cp = character(text, next);
        // Python's $ also matches before a single final LF.
        return cp == U' ' || (cp == U'\n' && next == size - 1);
    }
};

struct LiteralRoute {
    size_t rank;
    size_t prefixes;
    Sdk sdk;
};

struct Node {
    // Child node indices survive vector reallocation and bound the depth of
    // destruction even if a plugin supplies a very long command.
    std::vector<std::pair<char, size_t>> edges;
    std::vector<LiteralRoute> routes;
};

struct KindIndex {
    std::vector<size_t> unfiltered;
    std::vector<Node> nodes{1};

    static auto edge(const Node& node, char ch) {
        return std::lower_bound(node.edges.begin(), node.edges.end(), ch,
                                [](const auto& item, char c) { return item.first < c; });
    }

    void insert(const std::string& key, LiteralRoute route) {
        size_t id = 0;
        for (char ch : key) {
            auto& node = nodes[id];
            const auto it = edge(node, ch);
            if (it != node.edges.end() && it->first == ch) {
                id = it->second;
            } else {
                id = nodes.size();
                node.edges.emplace(it, ch, id);
                nodes.emplace_back();
            }
        }
        nodes[id].routes.push_back(route);
    }

    void collect(MatchText& input, const std::vector<PrefixSet>& prefix_sets,
                 std::vector<size_t>& ranks) const {
        ranks.insert(ranks.end(), unfiltered.begin(), unfiltered.end());
        const Node* node = &nodes.front();
        for (Py_ssize_t i = input.start; i < input.size && !node->edges.empty(); ++i) {
            const auto cp = fold_ascii_equivalent(character(input.text, i));
            if (cp > 127) break;
            const auto ch = static_cast<char>(cp);
            const auto it = edge(*node, ch);
            if (it == node->edges.end() || it->first != ch) break;
            node = &nodes[it->second];
            if (node->routes.empty() || !input.boundary(i + 1)) continue;
            for (const auto& route : node->routes) {
                if (input.qualified != Sdk::any && route.sdk != Sdk::any &&
                    route.sdk != input.qualified) continue;
                if (input.accepts(prefix_sets[route.prefixes])) ranks.push_back(route.rank);
            }
        }
    }
};

struct Registration {
    Ref slot;
    Ref priority;
    std::u32string kind;
    std::string command;
    size_t prefixes;
    Sdk sdk;
};

class RoutingTable {
    using PrefixIds = std::unordered_map<std::u32string, size_t>;
    std::unordered_map<std::u32string, KindIndex> kinds;
    KindIndex wildcard;
    std::vector<Ref> slots;
    std::vector<PrefixSet> prefix_sets;

    size_t intern_prefixes(PyObject* value, PrefixIds& ids) {
        auto chars = codepoints(value);
        std::transform(chars.begin(), chars.end(), chars.begin(), fold_ascii_equivalent);
        std::sort(chars.begin(), chars.end());
        chars.erase(std::unique(chars.begin(), chars.end()), chars.end());
        auto [it, inserted] = ids.try_emplace(chars, prefix_sets.size());
        if (inserted) {
            auto matcher = unicode_prefix_matcher(value, chars);
            prefix_sets.push_back({std::move(chars), std::move(matcher)});
        }
        return it->second;
    }

    Registration read_record(PyObject* record, PrefixIds& ids) {
        if (!PyTuple_Check(record) || PyTuple_Size(record) != 6) {
            PyErr_SetString(PyExc_TypeError, "router records must be 6-tuples");
            throw PythonError{};
        }
        auto* slot = PyTuple_GetItem(record, 0);
        auto* priority = PyTuple_GetItem(record, 1);
        auto* sdk = PyTuple_GetItem(record, 2);
        auto* kind = PyTuple_GetItem(record, 3);
        auto* command = PyTuple_GetItem(record, 4);
        auto* prefixes = PyTuple_GetItem(record, 5);
        if (!PyLong_Check(slot) || !PyLong_Check(priority) || !PyUnicode_Check(sdk) ||
            !PyUnicode_Check(kind) || !PyUnicode_Check(command) || !PyUnicode_Check(prefixes)) {
            PyErr_SetString(PyExc_TypeError, "router record requires (int, int, str, str, str, str)");
            throw PythonError{};
        }
        auto key = literal_command(command);
        const size_t prefix_id = key.empty() ? 0 : intern_prefixes(prefixes, ids);
        // PyNumber_Index gives an exact int on 3.10+, including for subclasses.
        return {checked(PyNumber_Index(slot)), checked(PyNumber_Index(priority)),
                codepoints(kind), std::move(key), prefix_id, sdk_of(sdk)};
    }

public:
    explicit RoutingTable(PyObject* records) {
        auto iterator = checked(PyObject_GetIter(records));
        std::vector<Registration> rows;
        PrefixIds prefix_ids;
        while (Ref record{PyIter_Next(iterator.get())}) {
            rows.push_back(read_record(record.get(), prefix_ids));
        }
        if (PyErr_Occurred()) throw PythonError{};

        std::stable_sort(rows.begin(), rows.end(), [](const auto& a, const auto& b) {
            const int less = PyObject_RichCompareBool(a.priority.get(), b.priority.get(), Py_LT);
            if (less < 0) throw PythonError{};
            return less != 0;
        });
        slots.reserve(rows.size());
        for (auto& row : rows) {
            auto& index = row.kind == U"*" ? wildcard : kinds[row.kind];
            const auto rank = slots.size();
            if (row.command.empty()) {
                index.unfiltered.push_back(rank);
            } else {
                index.insert(row.command, {rank, row.prefixes, row.sdk});
            }
            slots.push_back(std::move(row.slot));
        }
    }

    PyObject* match(PyObject* kind, PyObject* text) const {
        MatchText input(text);
        std::vector<size_t> ranks;
        wildcard.collect(input, prefix_sets, ranks);
        const auto it = kinds.find(codepoints(kind));
        if (it != kinds.end()) it->second.collect(input, prefix_sets, ranks);
        // Each contributing list is already in priority/registration order.
        // Ancestor commands, wildcard records and specific kinds may interleave.
        if (!std::is_sorted(ranks.begin(), ranks.end())) std::sort(ranks.begin(), ranks.end());
        auto result = checked(PyTuple_New(static_cast<Py_ssize_t>(ranks.size())));
        Py_ssize_t pos = 0;
        for (size_t rank : ranks) {
            if (PyTuple_SetItem(result.get(), pos++, Py_NewRef(slots[rank].get())) < 0) {
                throw PythonError{};
            }
        }
        return result.release();
    }

    int traverse(visitproc visit, void* arg) const {
        // slots contains only exact (non-GC) ints.
        for (const auto& prefixes : prefix_sets) Py_VISIT(prefixes.unicode_match.get());
        return 0;
    }
};

struct RouterObject {
    PyObject_HEAD
    RoutingTable* table;
};

PyObject* router_new(PyTypeObject* type, PyObject* args, PyObject* kwargs) {
    static const char* names[] = {"records", nullptr};
    PyObject* records;
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "O:Router", const_cast<char**>(names),
                                     &records)) return nullptr;
    return python_call([&]() {
        auto table = std::make_unique<RoutingTable>(records);
        auto obj = checked(PyType_GenericAlloc(type, 0));
        reinterpret_cast<RouterObject*>(obj.get())->table = table.release();
        return obj.release();
    });
}

int router_traverse(PyObject* obj, visitproc visit, void* arg) {
    Py_VISIT(Py_TYPE(obj));
    auto* table = reinterpret_cast<RouterObject*>(obj)->table;
    return table ? table->traverse(visit, arg) : 0;
}

int router_clear(PyObject* obj) {
    auto* self = reinterpret_cast<RouterObject*>(obj);
    delete std::exchange(self->table, nullptr);
    return 0;
}

void router_dealloc(PyObject* obj) {
    auto* type = Py_TYPE(obj);
    PyObject_GC_UnTrack(obj);
    router_clear(obj);
    PyObject_GC_Del(obj);
    Py_DECREF(type);
}

PyObject* router_match(PyObject* obj, PyObject* args, PyObject* kwargs) {
    static const char* names[] = {"kind", "text", nullptr};
    PyObject *kind, *text;
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "UU:match", const_cast<char**>(names),
                                     &kind, &text)) return nullptr;
    auto* table = reinterpret_cast<RouterObject*>(obj)->table;
    if (!table) {
        PyErr_SetString(PyExc_RuntimeError, "router has been cleared");
        return nullptr;
    }
    return python_call([&]() { return table->match(kind, text); });
}

PyObject* split_arguments(PyObject*, PyObject* args, PyObject* kwargs) {
    static const char* names[] = {"arguments", "subcommand", nullptr};
    PyObject *arguments, *subcommand = Py_None;
    if (!PyArg_ParseTupleAndKeywords(args, kwargs, "U|O:split_arguments",
                                     const_cast<char**>(names), &arguments, &subcommand)) return nullptr;
    if (subcommand != Py_None && !PyUnicode_Check(subcommand)) {
        PyErr_SetString(PyExc_TypeError, "subcommand must be str or None");
        return nullptr;
    }
    return python_call([&]() {
        Ref parameters;
        if (length(arguments) == 0) {
            parameters = checked(PyList_New(0));
        } else {
            auto space = checked(PyUnicode_FromString(" "));
            parameters = checked(PyUnicode_Split(arguments, space.get(), -1));
        }
        if (subcommand == Py_None) return PyTuple_Pack(2, parameters.get(), arguments);
        if (PyList_Insert(parameters.get(), 0, subcommand) < 0) throw PythonError{};
        auto joined = checked(PyUnicode_FromFormat("%U %U", subcommand, arguments));
        auto stripped = checked(PyObject_CallMethod(joined.get(), "strip", nullptr));
        return PyTuple_Pack(2, parameters.get(), stripped.get());
    });
}

// PyMethodDef's unprototyped slot also holds METH_KEYWORDS (three-argument)
// functions. Use a generic function pointer in between for strict compilers.
using GenericFunction = void (*)();
#define KEYWORDS_FN(fn) reinterpret_cast<PyCFunction>(reinterpret_cast<GenericFunction>(fn))

PyMethodDef router_methods[] = {
    {"match", KEYWORDS_FN(router_match), METH_VARARGS | METH_KEYWORDS,
     "match($self, kind, text)\n--\n\nReturn candidate slots in stable priority order."},
    {nullptr, nullptr, 0, nullptr},
};
PyType_Slot router_slots[] = {
    {Py_tp_doc, const_cast<char*>("Router(records)\n--\n\nImmutable index over event registrations.")},
    {Py_tp_new, reinterpret_cast<void*>(router_new)},
    {Py_tp_dealloc, reinterpret_cast<void*>(router_dealloc)},
    {Py_tp_traverse, reinterpret_cast<void*>(router_traverse)},
    {Py_tp_clear, reinterpret_cast<void*>(router_clear)},
    {Py_tp_methods, router_methods},
    {0, nullptr},
};
PyType_Spec router_spec = {
    "_pagermaid_native.Router", sizeof(RouterObject), 0,
    Py_TPFLAGS_DEFAULT | Py_TPFLAGS_HAVE_GC | Py_TPFLAGS_IMMUTABLETYPE, router_slots,
};
PyMethodDef module_methods[] = {
    {"split_arguments", KEYWORDS_FN(split_arguments), METH_VARARGS | METH_KEYWORDS,
     "split_arguments($module, arguments, subcommand=None)\n--\n\nReturn (parameter, arguments) for a command capture."},
    {nullptr, nullptr, 0, nullptr},
};
#undef KEYWORDS_FN

int module_exec(PyObject* module) {
    Ref type(PyType_FromSpec(&router_spec));
    if (!type) return -1;
    if (PyModule_AddObjectRef(module, "Router", type.get()) < 0) return -1;
    if (add_runtime_functions(module) < 0) return -1;
    return add_watchdog_functions(module);
}

PyModuleDef_Slot module_slots[] = {
    {Py_mod_exec, reinterpret_cast<void*>(module_exec)},
    {0, nullptr},
};
PyModuleDef module_def = {
    PyModuleDef_HEAD_INIT, "_pagermaid_native", "Indexed PagerMaid event routing.",
    0, module_methods, module_slots, nullptr, nullptr, nullptr,
};

}  // namespace

PyMODINIT_FUNC PyInit__pagermaid_native() {
    return PyModuleDef_Init(&module_def);
}
