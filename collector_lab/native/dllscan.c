typedef void *HANDLE;
typedef unsigned long DWORD;
typedef unsigned long long SIZE_T;
typedef int BOOL;
typedef void *LPVOID;
typedef void *HINSTANCE;
typedef unsigned long *LPDWORD;
typedef void *LPCVOID;
typedef unsigned long long ULONG_PTR;

#define DLL_PROCESS_ATTACH 1
#define INVALID_HANDLE_VALUE ((HANDLE)-1)
#define FILE_APPEND_DATA 0x00000002
#define FILE_SHARE_READ 0x00000001
#define FILE_SHARE_WRITE 0x00000002
#define OPEN_ALWAYS 4
#define FILE_ATTRIBUTE_NORMAL 0x00000080
#define FILE_END 2
#define WINAPI __stdcall
#define MEM_COMMIT 0x1000
#define MEM_PRIVATE 0x20000

typedef struct _FILETIME { DWORD low; DWORD high; } FILETIME;
typedef union { FILETIME ft; unsigned long long v; } FILETIME64;
typedef struct { DWORD low; long high; } LARGE_INTEGER_S;

typedef struct _MBI {
    void *BaseAddress;
    void *AllocationBase;
    DWORD AllocationProtect;
    DWORD Alignment1;
    SIZE_T RegionSize;
    DWORD State;
    DWORD Protect;
    DWORD Type;
    DWORD Alignment2;
} MBI;

extern HANDLE WINAPI CreateFileW(const unsigned short *name, DWORD access, DWORD share, void *security, DWORD creation, DWORD flags, HANDLE template);
extern BOOL WINAPI WriteFile(HANDLE file, const void *buffer, DWORD bytes, LPDWORD written, void *overlapped);
extern BOOL WINAPI CloseHandle(HANDLE object);
extern DWORD WINAPI SetFilePointer(HANDLE file, long distance, long *distanceHigh, DWORD method);
extern HANDLE WINAPI CreateThread(void *attrs, SIZE_T stack, DWORD (WINAPI *start)(LPVOID), LPVOID param, DWORD flags, LPDWORD tid);
extern void WINAPI Sleep(DWORD ms);
extern BOOL WINAPI QueryPerformanceCounter(LARGE_INTEGER_S *value);
extern SIZE_T WINAPI VirtualQuery(const void *address, MBI *buffer, SIZE_T length);

static HANDLE g_log;
static HANDLE g_debug;
static unsigned long long g_lastSeq;
static int g_first = 1;

static void OpenLog(void)
{
    static const unsigned short events[] = {'C',':','\\','c','o','l','l','e','c','t','o','r','_','l','a','b','\\','d','l','l','s','c','a','n','_','e','v','e','n','t','s','.','c','s','v',0};
    g_log = CreateFileW(events, FILE_APPEND_DATA, FILE_SHARE_READ | FILE_SHARE_WRITE, 0, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, 0);
    if (g_log != INVALID_HANDLE_VALUE) SetFilePointer(g_log, 0, 0, FILE_END);
    {
        static const unsigned short debug[] = {'C',':','\\','c','o','l','l','e','c','t','o','r','_','l','a','b','\\','d','l','l','s','c','a','n','_','d','e','b','u','g','.','c','s','v',0};
        g_debug = CreateFileW(debug, FILE_APPEND_DATA, FILE_SHARE_READ | FILE_SHARE_WRITE, 0, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, 0);
        if (g_debug != INVALID_HANDLE_VALUE) SetFilePointer(g_debug, 0, 0, FILE_END);
    }
}

static void WriteString(const char *s, int len)
{
    DWORD written = 0;
    if (g_log != INVALID_HANDLE_VALUE) WriteFile(g_log, s, (DWORD)len, &written, 0);
}

static void WriteU64To(HANDLE h, unsigned long long v)
{
    char tmp[24];
    int n = 0;
    DWORD written;
    if (v == 0) { WriteFile(h, "0", 1, &written, 0); return; }
    while (v > 0) { tmp[n++] = (char)('0' + (v % 10)); v /= 10; }
    while (n > 0) { char c = tmp[--n]; WriteFile(h, &c, 1, &written, 0); }
}

static void WriteU64(unsigned long long v)
{
    WriteU64To(g_log, v);
}

static void DebugLine(int round, int regions, int hits, unsigned long long maxSeq)
{
    if (g_debug == INVALID_HANDLE_VALUE) return;
    WriteU64To(g_debug, (unsigned long long)round); WriteFile(g_debug, ",", 1, 0, 0);
    WriteU64To(g_debug, (unsigned long long)regions); WriteFile(g_debug, ",", 1, 0, 0);
    WriteU64To(g_debug, (unsigned long long)hits); WriteFile(g_debug, ",", 1, 0, 0);
    WriteU64To(g_debug, maxSeq); WriteFile(g_debug, ",", 1, 0, 0);
    WriteU64To(g_debug, (unsigned long long)g_first); WriteFile(g_debug, "\r\n", 2, 0, 0);
}

static void LogEvent(unsigned long long seq, unsigned long long ticks)
{
    WriteU64(ticks); WriteString(",",1); WriteU64(seq); WriteString(",dll_inproc\r\n",13);
}

static int IsMagic(const unsigned char *p)
{
    static const unsigned char magic[7] = {'Q','N','L','K','M','S','G'};
    return p[0]==magic[0] && p[1]==magic[1] && p[2]==magic[2] && p[3]==magic[3] && p[4]==magic[4] && p[5]==magic[5] && p[6]==magic[6];
}

static DWORD WINAPI ScanThread(LPVOID param)
{
    (void)param;
    OpenLog();
    for (int round = 0; round < 80; round++) {
    int regions = 0, hits = 0;
    unsigned long long maxSeq = 0;
    unsigned long long addr = 0x10000ULL;
    while (addr < 0x7ffffffe0000ULL) {
        MBI mbi;
        if (VirtualQuery((const void*)addr, &mbi, sizeof(mbi)) == 0) break;
        unsigned long long base = (unsigned long long)mbi.BaseAddress;
        unsigned long long size = mbi.RegionSize;
        if (size == 0) break;
        int readable = (mbi.State & MEM_COMMIT) && (mbi.Type & MEM_PRIVATE) &&
            (mbi.Protect == 0x04 || mbi.Protect == 0x08 || mbi.Protect == 0x40 || mbi.Protect == 0x80);
        if (readable && size >= 1024*1024 && size <= 1024ULL*1024*1024) {
            regions++;
            const unsigned char *p = (const unsigned char*)base;
            SIZE_T end = size >= 256 ? size - 256 : 0;
            for (SIZE_T i = 0; i < end; i++) {
                if (IsMagic(p + i)) {
                    unsigned long long seq = *(const unsigned long long*)(p + i + 8);
                    long long gen = *(const long long*)(p + i + 16);
                    int msgLen = *(const int*)(p + i + 32);
                    if (seq != 0 && gen > 638000000000000000LL && msgLen >= 0 && msgLen <= 200) {
                        if (seq > maxSeq) maxSeq = seq;
                        hits++;
                        if (g_first) {
                            if (seq > g_lastSeq) g_lastSeq = seq;
                        } else if (seq > g_lastSeq) {
                            g_lastSeq = seq;
                            LARGE_INTEGER_S qpc;
                            QueryPerformanceCounter(&qpc);
                            unsigned long long qpcv = (unsigned long long)qpc.low | (((unsigned long long)qpc.high) << 32);
                            LogEvent(seq, qpcv);
                        }
                        i += 255;
                    }
                }
            }
        }
        addr = base + size;
    }
    DebugLine(round, regions, hits, maxSeq);
    g_first = 0;
    Sleep(250);
    }
    return 0;
}

BOOL WINAPI DllMain(HINSTANCE instance, DWORD reason, LPVOID reserved)
{
    (void)instance; (void)reserved;
    if (reason == DLL_PROCESS_ATTACH) {
        static const unsigned short path[] = {'C',':','\\','c','o','l','l','e','c','t','o','r','_','l','a','b','\\','i','n','j','e','c','t','e','d','.','t','x','t',0};
        static const char msg[10] = {'i','n','j','e','c','t','e','d','\r','\n'};
        HANDLE h = CreateFileW(path, FILE_APPEND_DATA, FILE_SHARE_READ | FILE_SHARE_WRITE, 0, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, 0);
        if (h != INVALID_HANDLE_VALUE) {
            DWORD written = 0;
            SetFilePointer(h, 0, 0, FILE_END);
            WriteFile(h, msg, sizeof(msg), &written, 0);
            CloseHandle(h);
        }
        CreateThread(0, 0, ScanThread, 0, 0, 0);
    }
    return 1;
}
