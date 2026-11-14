typedef void *HANDLE; typedef unsigned long DWORD; typedef int BOOL; typedef void *LPVOID; typedef void *HINSTANCE; typedef unsigned long *LPDWORD; typedef unsigned long long SIZE_T;
#define DLL_PROCESS_ATTACH 1
#define INVALID_HANDLE_VALUE ((HANDLE)-1)
#define FILE_APPEND_DATA 2
#define FILE_SHARE_READ 1
#define FILE_SHARE_WRITE 2
#define OPEN_ALWAYS 4
#define FILE_ATTRIBUTE_NORMAL 128
#define FILE_END 2
#define WINAPI __stdcall
extern HANDLE WINAPI CreateFileW(const unsigned short*,DWORD,DWORD,void*,DWORD,DWORD,HANDLE);
extern BOOL WINAPI WriteFile(HANDLE,const void*,DWORD,LPDWORD,void*);
extern BOOL WINAPI CloseHandle(HANDLE);
extern DWORD WINAPI SetFilePointer(HANDLE,long,long*,DWORD);
extern HANDLE WINAPI CreateThread(void*,SIZE_T,DWORD (WINAPI*)(LPVOID),LPVOID,DWORD,LPDWORD);
extern void WINAPI Sleep(DWORD);
static DWORD WINAPI Thread(LPVOID p){ (void)p; HANDLE h=CreateFileW(L"C:\\collector_lab\\dllthread.txt",FILE_APPEND_DATA,FILE_SHARE_READ|FILE_SHARE_WRITE,0,OPEN_ALWAYS,FILE_ATTRIBUTE_NORMAL,0); if(h!=INVALID_HANDLE_VALUE){DWORD w; SetFilePointer(h,0,0,FILE_END); for(int i=0;i<10;i++){WriteFile(h,"tick\r\n",6,&w,0); Sleep(200);} CloseHandle(h);} return 0; }
BOOL WINAPI DllMain(HINSTANCE i,DWORD r,LPVOID v){(void)i;(void)v; if(r==DLL_PROCESS_ATTACH) CreateThread(0,0,Thread,0,0,0); return 1;}
