// A crash inside native code leaves a report: what was being computed, where it failed, and on
// Windows a small dump (stacks only) that a debugger opens.
#include "occt_c_api.h"

#include <cstdio>
#include <cstring>

namespace {
char g_dir[1024] = {};
// The last step any thread began. Read only while the process is going down.
char g_step[256] = "nothing";
}

extern "C" void occt_note_step(const char* name) {
    if (!name) return;
    std::strncpy(g_step, name, sizeof(g_step) - 1);
}

#ifdef _WIN32
#define NOMINMAX
#include <windows.h>
#include <dbghelp.h>
#pragma comment(lib, "dbghelp.lib")

namespace {
LONG WINAPI on_crash(EXCEPTION_POINTERS* e) {
    SYSTEMTIME t;
    GetSystemTime(&t);
    char stamp[64], path[1200], text[1024];
    std::snprintf(stamp, sizeof(stamp), "%04d-%02d-%02dT%02d-%02d-%02dZ", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    HMODULE module = nullptr;
    char module_name[MAX_PATH] = "?";
    void* at = e->ExceptionRecord->ExceptionAddress;
    if (GetModuleHandleExA(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, static_cast<LPCSTR>(at), &module)) {
        GetModuleFileNameA(module, module_name, MAX_PATH);
    }
    const char* file = std::strrchr(module_name, '\\');
    const int n = std::snprintf(text, sizeof(text), "%s CRASH code 0x%08lX in %s+0x%llX while computing \"%s\"\r\n", stamp,
                                e->ExceptionRecord->ExceptionCode, file ? file + 1 : module_name,
                                static_cast<unsigned long long>(static_cast<char*>(at) - reinterpret_cast<char*>(module)), g_step);
    DWORD written = 0;
    std::snprintf(path, sizeof(path), "%s\\server-crashes.log", g_dir);
    HANDLE f = CreateFileA(path, FILE_APPEND_DATA, FILE_SHARE_READ, nullptr, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (f != INVALID_HANDLE_VALUE) {
        WriteFile(f, text, n > 0 ? static_cast<DWORD>(std::strlen(text)) : 0, &written, nullptr);
        CloseHandle(f);
    }
    WriteFile(GetStdHandle(STD_ERROR_HANDLE), text, static_cast<DWORD>(std::strlen(text)), &written, nullptr);
    std::snprintf(path, sizeof(path), "%s\\server-%s.dmp", g_dir, stamp);
    f = CreateFileA(path, GENERIC_WRITE, 0, nullptr, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (f != INVALID_HANDLE_VALUE) {
        MINIDUMP_EXCEPTION_INFORMATION info{GetCurrentThreadId(), e, FALSE};
        MiniDumpWriteDump(GetCurrentProcess(), GetCurrentProcessId(), f, MiniDumpNormal, &info, nullptr, nullptr);
        CloseHandle(f);
    }
    return EXCEPTION_CONTINUE_SEARCH;
}
}

extern "C" void occt_report_crashes(const char* dir) {
    std::strncpy(g_dir, dir, sizeof(g_dir) - 1);
    SetUnhandledExceptionFilter(on_crash);
}

#else
#include <csignal>
#include <ctime>
#include <initializer_list>
#include <execinfo.h>
#include <fcntl.h>
#include <unistd.h>

namespace {
char g_file[1100] = {};

void say(int fd, const char* s) { if (write(fd, s, std::strlen(s)) < 0) {} }

void on_crash(int sig) {
    // Only functions that are safe in a signal handler.
    void* frames[64];
    const int n = backtrace(frames, 64);
    const int file = open(g_file, O_WRONLY | O_CREAT | O_APPEND, 0600);
    for (int fd : {file, 2}) {
        if (fd < 0) continue;
        say(fd, sig == SIGSEGV ? "CRASH SIGSEGV" : sig == SIGFPE ? "CRASH SIGFPE" : sig == SIGABRT ? "CRASH SIGABRT" : "CRASH");
        say(fd, " while computing \"");
        say(fd, g_step);
        say(fd, "\"\n");
        backtrace_symbols_fd(frames, n, fd);
    }
    signal(sig, SIG_DFL);
    raise(sig);
}
}

extern "C" void occt_report_crashes(const char* dir) {
    std::strncpy(g_dir, dir, sizeof(g_dir) - 1);
    std::snprintf(g_file, sizeof(g_file), "%s/server-crashes.log", g_dir);
    void* warm[1];
    backtrace(warm, 1); // Loads what it needs now, not in the handler.
    for (int sig : {SIGSEGV, SIGFPE, SIGABRT, SIGBUS, SIGILL}) signal(sig, on_crash);
}
#endif
