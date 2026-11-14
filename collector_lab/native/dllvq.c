typedef void *HANDLE; typedef unsigned long DWORD; typedef unsigned long long SIZE_T; typedef int BOOL; typedef void *LPVOID; typedef void *HINSTANCE; typedef unsigned long *LPDWORD;
#define DLL_PROCESS_ATTACH 1
#define INVALID_HANDLE_VALUE ((HANDLE)-1)
#define FILE_APPEND_DATA 2
#define FILE_SHARE_READ 1
#define FILE_SHARE_WRITE 2
#define OPEN_ALWAYS 4
#define FILE_ATTRIBUTE_NORMAL 128
#define FILE_END 2
#define WINAPI __stdcall
typedef struct _MBI { void *Base; void *AllocBase; DWORD AllocProtect; DWORD Align1; SIZE_T RegionSize; DWORD State; DWORD Protect; DWORD Type; DWORD Align2; } MBI;
extern HANDLE WINAPI CreateFileW(const unsigned short*,DWORD,DWORD,void*,DWORD,DWORD,HANDLE);
extern BOOL WINAPI WriteFile(HANDLE,const void*,DWORD,LPDWORD,void*);
extern BOOL WINAPI CloseHandle(HANDLE);
extern DWORD WINAPI SetFilePointer(HANDLE,long,long*,DWORD);
extern HANDLE WINAPI CreateThread(void*,SIZE_T,DWORD (WINAPI*)(LPVOID),LPVOID,DWORD,LPDWORD);
extern SIZE_T WINAPI VirtualQuery(const void*,MBI*,SIZE_T);
static void Hex(HANDLE h,unsigned long long v){char t[20];int n=0;DWORD w; if(!v){WriteFile(h,"0",1,&w,0);return;} while(v){int d=v&15;t[n++]=d<10?'0'+d:'A'+d-10;v>>=4;} while(n){char c=t[--n];WriteFile(h,&c,1,&w,0);}}
static DWORD WINAPI Thread(LPVOID p){(void)p; HANDLE h=CreateFileW(L"C:\\collector_lab\\dllvq.txt",FILE_APPEND_DATA,FILE_SHARE_READ|FILE_SHARE_WRITE,0,OPEN_ALWAYS,FILE_ATTRIBUTE_NORMAL,0); if(h!=INVALID_HANDLE_VALUE){DWORD w; SetFilePointer(h,0,0,FILE_END); MBI m; SIZE_T r=VirtualQuery((const void*)0x10000,&m,sizeof(m)); WriteFile(h,"r=",2,&w,0); Hex(h,r); WriteFile(h," base=",6,&w,0); Hex(h,(unsigned long long)m.Base); WriteFile(h," size=",6,&w,0); Hex(h,m.RegionSize); WriteFile(h," state=",7,&w,0); Hex(h,m.State); WriteFile(h," prot=",6,&w,0); Hex(h,m.Protect); WriteFile(h," type=",6,&w,0); Hex(h,m.Type); WriteFile(h,"\r\n",2,&w,0); CloseHandle(h);} return 0;}
BOOL WINAPI DllMain(HINSTANCE i,DWORD r,LPVOID v){(void)i;(void)v; if(r==DLL_PROCESS_ATTACH)CreateThread(0,0,Thread,0,0,0); return 1;}
