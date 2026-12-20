#pragma once

#include <Python.h>
#include <filesystem>
#include <memory>
#include <new>
#include <stdexcept>
#include <string>
#include <string_view>
#include <system_error>
#include <unordered_map>
#include <utility>
#include <vector>

namespace pagermaid_runtime {

struct Decref {
    void operator()(PyObject* object) const { Py_XDECREF(object); }
};
using Object = std::unique_ptr<PyObject, Decref>;

struct WithoutGIL {
    PyThreadState* thread = PyEval_SaveThread();
    ~WithoutGIL() { PyEval_RestoreThread(thread); }
};

// Scan just the immediate directory. Disabled plugins are visible to the
// manager but never enter the list from which Python imports modules.
inline PyObject* scan_plugins(PyObject*, PyObject* directory) {
    try {
        Object path_object(PyOS_FSPath(directory));
        if (!path_object) return nullptr;
        std::filesystem::path root;
#ifdef _WIN32
        PyObject* decoded = nullptr;
        if (!PyUnicode_FSDecoder(path_object.get(), &decoded)) return nullptr;
        Object owner(decoded);
        Py_ssize_t length = 0;
        wchar_t* wide = PyUnicode_AsWideCharString(owner.get(), &length);
        if (!wide) return nullptr;
        std::unique_ptr<wchar_t, decltype(&PyMem_Free)> buffer(wide, PyMem_Free);
        root = std::wstring(buffer.get(), static_cast<size_t>(length));
#else
        PyObject* encoded = nullptr;
        if (!PyUnicode_FSConverter(path_object.get(), &encoded)) return nullptr;
        Object owner(encoded);
        root = std::string(PyBytes_AsString(owner.get()),
                           static_cast<size_t>(PyBytes_Size(owner.get())));
#endif
        std::vector<std::pair<std::filesystem::path, bool>> entries;
        {
            WithoutGIL release;
            const auto init = std::filesystem::path("__init__").native();
            for (const auto& entry : std::filesystem::directory_iterator(root)) {
                auto filename = entry.path().filename();
                // Compare the ASCII suffix without a locale-dependent conversion
                // of the full filename on Windows.
                const auto ext = filename.extension();
                const bool disabled = ext == ".disabled";
                if (disabled) filename.replace_extension();
                if (filename.extension() != ".py" || filename.native().front() == '.') continue;
                const auto stem = filename.stem();
                const auto& name = stem.native();
                if (name.size() >= init.size() &&
                    name.compare(name.size()-init.size(), init.size(), init) == 0) continue;
                std::error_code ec;
                if (entry.is_regular_file(ec)) entries.emplace_back(stem, disabled);
            }
        }
        Object active(PyList_New(0)), disabled(PyList_New(0));
        if (!active || !disabled) return nullptr;
        for (const auto& item : entries) {
            const auto& name = item.first.native();
#ifdef _WIN32
            Object py_name(PyUnicode_FromWideChar(name.data(), static_cast<Py_ssize_t>(name.size())));
#else
            Object py_name(PyUnicode_DecodeFSDefaultAndSize(name.data(), static_cast<Py_ssize_t>(name.size())));
#endif
            if (!py_name || PyList_Append(item.second ? disabled.get() : active.get(), py_name.get()) < 0)
                return nullptr;
        }
        return PyTuple_Pack(2, active.get(), disabled.get());
    } catch (const std::bad_alloc&) {
        return PyErr_NoMemory();
    } catch (const std::exception& error) {
        PyErr_SetString(PyExc_OSError, error.what());
        return nullptr;
    }
}

using Namespaces = std::unordered_map<std::string, unsigned>;
constexpr const char* capsule_name = "pagermaid.CommandNamespaces";

inline void destroy_namespaces(PyObject* capsule) {
    delete static_cast<Namespaces*>(PyCapsule_GetPointer(capsule, capsule_name));
}

inline PyObject* new_namespaces(PyObject*, PyObject*) {
    try {
        auto registry = std::make_unique<Namespaces>();
        PyObject* capsule = PyCapsule_New(registry.get(), capsule_name, destroy_namespaces);
        if (capsule) registry.release();
        return capsule;
    } catch (const std::bad_alloc&) {
        return PyErr_NoMemory();
    }
}

inline unsigned scope_bit(std::string_view scope) {
    if (scope == "app") return 1;
    if (scope == "pyro") return 2;
    if (scope == "modify") return 4;
    return 0;
}

inline PyObject* claim(PyObject*, PyObject* args) {
    PyObject* capsule;
    const char *command, *scope;
    if (!PyArg_ParseTuple(args, "Oss:claim", &capsule, &command, &scope)) return nullptr;
    auto* registry = static_cast<Namespaces*>(PyCapsule_GetPointer(capsule, capsule_name));
    if (!registry) return nullptr;
    const unsigned bit = scope_bit(scope);
    if (!bit) {
        PyErr_SetString(PyExc_ValueError, "Unknown command namespace");
        return nullptr;
    }
    try {
        (*registry)[command] |= bit;
        Py_RETURN_NONE;
    } catch (const std::bad_alloc&) {
        return PyErr_NoMemory();
    }
}

inline bool scope_prefix(std::string_view value, std::string_view prefix) {
    size_t offset = 0;
    for (const char expected : prefix) {
        if (offset >= value.size()) return false;
        // Python re.IGNORECASE also matches dotted and dotless I for ASCII i.
        // "modify" is the one supported qualifier containing that letter.
        if (expected == 'i' && value.size()-offset >= 2 &&
            static_cast<unsigned char>(value[offset]) == 0xc4 &&
            (static_cast<unsigned char>(value[offset+1]) == 0xb0 ||
             static_cast<unsigned char>(value[offset+1]) == 0xb1)) {
            offset += 2;
            continue;
        }
        auto actual = value[offset++];
        if (actual >= 'A' && actual <= 'Z') actual = static_cast<char>(actual + ('a'-'A'));
        if (actual != expected) return false;
    }
    return true;
}

// The dialect gate is applied in addition to each SDK's authorization filter.
// An ambiguous /command must never execute its side effect in both dialects.
inline PyObject* accepts_sudo(PyObject*, PyObject* args) {
    PyObject* capsule;
    const char *command, *scope, *text;
    Py_ssize_t length;
    if (!PyArg_ParseTuple(args, "Osss#:accepts_sudo", &capsule, &command, &scope, &text, &length))
        return nullptr;
    auto* registry = static_cast<Namespaces*>(PyCapsule_GetPointer(capsule, capsule_name));
    if (!registry) return nullptr;
    const std::string_view input(text, static_cast<size_t>(length));
    if (input.empty()) Py_RETURN_TRUE;
    if (scope_prefix(input, "/pyro:")) return PyBool_FromLong(scope_bit(scope) == 2);
    if (scope_prefix(input, "/modify:")) return PyBool_FromLong(scope_bit(scope) == 4);
    try {
        const auto found = registry->find(command);
        const unsigned mask = found == registry->end() ? 0 : found->second;
        if (input.front() == '/') return PyBool_FromLong((mask & (mask-1)) == 0);
        // A unique command is reachable with either original owner prefix.
        // When both APIs registered it, preserve each plugin's own prefix.
        if ((mask & 2) && (mask & 4)) {
            return PyBool_FromLong(scope_bit(scope) == (input.front() == '-' ? 4u : 2u));
        }
        Py_RETURN_TRUE;
    } catch (const std::bad_alloc&) {
        return PyErr_NoMemory();
    }
}

// Python compiles and caches an inspect.signature once per callback. Bind the
// plan to current service values for each invocation: hooks can replace services
// or supply keyword overrides without having to re-register the callback.
inline PyObject* bind_arguments(PyObject*, PyObject* args) {
    PyObject *plan, *message, *lookup, *values;
    if (!PyArg_ParseTuple(args, "O!OOO!:bind_arguments", &PyTuple_Type, &plan, &message,
                          &lookup, &PyDict_Type, &values)) return nullptr;
    for (Py_ssize_t i = 0, count = PyTuple_Size(plan); i < count; ++i) {
        PyObject* spec = PyTuple_GetItem(plan, i);
        if (!PyTuple_Check(spec) || PyTuple_Size(spec) != 3) {
            PyErr_SetString(PyExc_ValueError, "Expected a three-element parameter descriptor");
            return nullptr;
        }
        PyObject* name = PyTuple_GetItem(spec, 0);
        PyObject* annotation = PyTuple_GetItem(spec, 1);
        PyObject* fallback = PyTuple_GetItem(spec, 2);
        int supplied = PyDict_Contains(values, name);
        if (supplied < 0) return nullptr;
        if (supplied) continue;

        Object value;
        if (PyUnicode_Check(annotation) && PyUnicode_CompareWithASCIIString(annotation, "Message") == 0) {
            Py_INCREF(message);
            value.reset(message);
        } else {
            value.reset(PyObject_CallFunctionObjArgs(lookup, annotation, nullptr));
        }
        if (!value) return nullptr;
        // A valid injected SqliteDict may be empty. Truth-testing it both
        // loses the binding and performs an unnecessary SQL count.
        if (value.get() == Py_None) {
            if (fallback == Py_None) {
                Py_INCREF(message);
                value.reset(message);
            } else {
                value.reset(PyObject_CallFunctionObjArgs(lookup, fallback, nullptr));
                if (!value) return nullptr;
            }
        }
        if (PyDict_SetItem(values, name, value.get()) < 0) return nullptr;
    }
    Py_INCREF(values);
    return values;
}

} // namespace pagermaid_runtime

inline int add_runtime_functions(PyObject* module) {
    using namespace pagermaid_runtime;
    static PyMethodDef functions[] = {
        {"scan_plugins", scan_plugins, METH_O, "List enabled and disabled local Python plugins."},
        {"new_namespaces", new_namespaces, METH_NOARGS, "Create a command ownership registry."},
        {"claim", claim, METH_VARARGS, "Register an alias or command in a plugin namespace."},
        {"accepts_sudo", accepts_sudo, METH_VARARGS, "Select the dialect for a sudo command."},
        {"bind_arguments", bind_arguments, METH_VARARGS, "Bind a plugin's compiled injection plan."},
        {nullptr, nullptr, 0, nullptr}
    };
    return PyModule_AddFunctions(module, functions);
}
