typedef void *HANDLE;
typedef unsigned long DWORD;
typedef int BOOL;
typedef void *LPVOID;
typedef void *HINSTANCE;
typedef unsigned long *LPDWORD;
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

extern HANDLE WINAPI CreateFileW(const unsigned short *name, DWORD access, DWORD share, void *security, DWORD creation, DWORD flags, HANDLE template);
extern BOOL WINAPI WriteFile(HANDLE file, const void *buffer, DWORD bytes, LPDWORD written, void *overlapped);
extern BOOL WINAPI CloseHandle(HANDLE object);
extern DWORD WINAPI SetFilePointer(HANDLE file, long distance, long *distanceHigh, DWORD method);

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
    }
    return 1;
}
