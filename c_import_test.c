/* Проверка импорта Game SDK: gw_sdk.h + guildwyd_game_sdk.dll.
   Аргументы: 1) имя DLL  2) game_id (0 = взять из GW_GAME_ID).
   Имитирует то, что делает движок игры (C/C++). */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include "gw_sdk.h"

typedef enum GW_Result(__cdecl *pfn_Init)(uint64_t);
typedef void(__cdecl *pfn_Shutdown)(void);
typedef void(__cdecl *pfn_Tick)(void);
typedef enum GW_State(__cdecl *pfn_GetState)(void);
typedef bool(__cdecl *pfn_IsDlc)(uint64_t);
typedef enum GW_Result(__cdecl *pfn_Unlock)(const char *);
typedef enum GW_Result(__cdecl *pfn_Progress)(const char *, uint32_t);
typedef void(__cdecl *pfn_SetCb)(GW_AchievementCb, void *);

static void __cdecl on_unlock(const char *api_name, const char *title, const char *icon, void *user)
{
    (void)icon;
    (void)user;
    printf("  [callback] achievement: %s (%s)\n", api_name, title);
}

int main(int argc, char **argv)
{
    const char *dll_name = (argc > 1) ? argv[1] : "guildwyd_game_sdk.dll";
    uint64_t gid = (argc > 2) ? _strtoui64(argv[2], NULL, 10) : 0;

    HMODULE h = LoadLibraryA(dll_name);
    if (!h)
    {
        printf("FAIL LoadLibrary(%s) error=%lu\n", dll_name, GetLastError());
        return 1;
    }
    printf("OK  DLL loaded: %s\n", dll_name);

    const char *names[] = {
        "GW_Init", "GW_Shutdown", "GW_Tick", "GW_GetState",
        "GW_IsDlcInstalled", "GW_UnlockAchievement",
        "GW_SetAchievementProgress", "GW_SetAchievementCallback"};
    void *ptrs[8] = {0};
    for (int i = 0; i < 8; i++)
    {
        ptrs[i] = (void *)GetProcAddress(h, names[i]);
        if (!ptrs[i])
        {
            printf("FAIL export missing: %s\n", names[i]);
            return 2;
        }
    }
    printf("OK  all 8 exports resolved\n");

    pfn_Init init = (pfn_Init)ptrs[0];
    pfn_Shutdown shutdown = (pfn_Shutdown)ptrs[1];
    pfn_Tick tick = (pfn_Tick)ptrs[2];
    pfn_GetState get_state = (pfn_GetState)ptrs[3];
    pfn_Unlock unlock = (pfn_Unlock)ptrs[5];
    pfn_Progress progress = (pfn_Progress)ptrs[6];
    pfn_SetCb set_cb = (pfn_SetCb)ptrs[7];

    set_cb((GW_AchievementCb)on_unlock, NULL);

    enum GW_Result r = init(gid);
    printf("GW_Init(%llu) = %d (0=Ok, 2=InvalidArgument)\n", (unsigned long long)gid, (int)r);
    if (r != GW_RESULT_OK)
    {
        printf("state after failed init = %d (0=Uninitialized)\n", (int)get_state());
        return 3;
    }

    printf("state after init  = %d (1=NoLauncher, 2=Offline, 3=Online)\n", (int)get_state());
    printf("unlock            = %d\n", (int)unlock("first_blood"));

    for (int i = 0; i < 3; i++)
    {
        Sleep(1000);
        tick();
    }
    printf("state after ticks = %d\n", (int)get_state());

    shutdown();
    printf("OK  GW_Shutdown done\n");
    return 0;
}
