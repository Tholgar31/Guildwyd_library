using System;
using System.Runtime.InteropServices;
using System.Text;

namespace GuildWyd
{
    /// <summary>Коды возврата C ABI (зеркало GW_Result из gw_sdk.h).</summary>
    public enum Result
    {
        Ok = 0,
        NotInitialized = 1,
        InvalidArgument = 2,
        InternalError = 3,
        /// <summary>Игру ни разу не запускал лаунчер — идентичность неизвестна.</summary>
        NoLauncher = 4,
    }

    /// <summary>Состояние SDK (зеркало GW_State из gw_sdk.h).</summary>
    public enum State
    {
        /// <summary>GW_Init не вызывался.</summary>
        Uninitialized = 0,
        /// <summary>Лаунчер не запускал игру — офлайн навсегда в этой сессии.</summary>
        NoLauncher = 1,
        /// <summary>Сессия не поднялась — события копятся на диске, синк позже.</summary>
        Offline = 2,
        /// <summary>Сессия активна, события уходят на сервер.</summary>
        Online = 3,
    }

    /// <summary>Данные о разблокированной ачивке (приходят в OnAchievementUnlocked).</summary>
    public struct Achievement
    {
        /// <summary>api_name из кабинета разработчика (например "first_blood").</summary>
        public string ApiName;
        /// <summary>Отображаемое название.</summary>
        public string Title;
        /// <summary>Локальный путь к иконке (может быть пустым).</summary>
        public string IconPath;
    }

    /// <summary>
    /// Тонкая обёртка P/Invoke поверх guildwyd_game_sdk.dll.
    /// Не блокирует игру: сеть уходит в фоновый поток DLL, колбэки приходят в Tick().
    /// Используйте через GuildWydManager (он зовёт Init/Tick/Shutdown сам).
    /// </summary>
    public static class SDK
    {
        const string DllName = "guildwyd_game_sdk";

        // Все строки DLL отдаёт в UTF-8 (Rust-ядро). Принимаем как IntPtr и
        // декодируем вручную — работает на любой версии Unity/.NET без
        // MarshalAs(UnmanagedType.LPUTF8Str), который не везде доступен.
        static string PtrToUtf8(IntPtr ptr)
        {
            if (ptr == IntPtr.Zero) return null;
            int len = 0;
            while (Marshal.ReadByte(ptr, len) != 0) len++;
            if (len == 0) return string.Empty;
            byte[] buf = new byte[len];
            Marshal.Copy(ptr, buf, 0, len);
            return Encoding.UTF8.GetString(buf);
        }

        // Строку в DLL передаём как UTF-8 без BOM: AllocHGlobal + Copy + нуль-терминатор.
        // Буфер живёт только на время вызова — DLL копирует строку у себя.
        static IntPtr Utf8FromString(string s)
        {
            if (s == null) return IntPtr.Zero;
            byte[] bytes = Encoding.UTF8.GetBytes(s);
            IntPtr ptr = Marshal.AllocHGlobal(bytes.Length + 1);
            Marshal.Copy(bytes, 0, ptr, bytes.Length);
            Marshal.WriteByte(ptr, bytes.Length, 0);
            return ptr;
        }

        // ---- колбэк разблокировки -------------------------------------------------

        // Сигнатура зеркалит GW_AchievementCb из gw_sdk.h. __cdecl — единственное
        // соглашение, которое Cdecl в UnmanagedFunctionPointer отображает корректно;
        // на x64 различия нет, но на будущих ARM-сборках так безопаснее.
        [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
        delegate void NativeAchievementCb(IntPtr apiName, IntPtr title, IntPtr iconPath, IntPtr user);

        // Колбэк на потоке игры (вызывается только из GW_Tick).
        public delegate void AchievementCallback(Achievement achievement);

        // Статическая ссылка — иначе GC может собрать делегат, пока DLL держит на него указатель.
        static NativeAchievementCb _nativeCb;
        static AchievementCallback _managedCb;

        static void OnNativeAchievement(IntPtr apiName, IntPtr title, IntPtr iconPath, IntPtr user)
        {
            var cb = _managedCb;
            if (cb == null) return;
            cb(new Achievement
            {
                ApiName = PtrToUtf8(apiName),
                Title = PtrToUtf8(title),
                IconPath = PtrToUtf8(iconPath),
            });
        }

        // ---- P/Invoke -------------------------------------------------------------

        [DllImport(DllName, CallingConvention = CallingConvention.Cdecl, EntryPoint = "GW_Init")]
        static extern Result GW_Init_raw();

        [DllImport(DllName, CallingConvention = CallingConvention.Cdecl, EntryPoint = "GW_Shutdown")]
        static extern void GW_Shutdown_raw();

        [DllImport(DllName, CallingConvention = CallingConvention.Cdecl, EntryPoint = "GW_Tick")]
        static extern void GW_Tick_raw();

        [DllImport(DllName, CallingConvention = CallingConvention.Cdecl, EntryPoint = "GW_GetState")]
        static extern State GW_GetState_raw();

        // bool в C ABI — один байт; обязательно U1, иначе маршалер прочитает Win32 BOOL (4 байта).
        [DllImport(DllName, CallingConvention = CallingConvention.Cdecl, EntryPoint = "GW_IsDlcInstalled")]
        [return: MarshalAs(UnmanagedType.U1)]
        static extern bool GW_IsDlcInstalled_raw(ulong dlcId);

        // Строки принимаем IntPtr и маршалим в UTF-8 вручную — см. комментарий выше.
        [DllImport(DllName, CallingConvention = CallingConvention.Cdecl, EntryPoint = "GW_UnlockAchievement")]
        static extern Result GW_UnlockAchievement_raw(IntPtr apiName);

        [DllImport(DllName, CallingConvention = CallingConvention.Cdecl, EntryPoint = "GW_SetAchievementProgress")]
        static extern Result GW_SetAchievementProgress_raw(IntPtr apiName, uint progress);

        [DllImport(DllName, CallingConvention = CallingConvention.Cdecl, EntryPoint = "GW_SetAchievementCallback")]
        static extern void GW_SetAchievementCallback_raw(NativeAchievementCb cb, IntPtr user);

        [DllImport(DllName, CallingConvention = CallingConvention.Cdecl, EntryPoint = "GW_SyncSaves")]
        internal static extern Result GW_SyncSaves_raw();

        // ---- Публичный API ---------------------------------------------------------

        /// <summary>
        /// Инициализация. game_id не нужен: идентичность приходит из env
        /// GW_SESSION_TICKET (его выставляет лаунчер), а без лаунчера —
        /// восстанавливается из реестра локальных установок. Вызывается один раз за процесс.
        /// </summary>
        public static Result Init() => GW_Init_raw();

        /// <summary>Финальный flush очереди. Зовите при выходе из игры.</summary>
        public static void Shutdown() => GW_Shutdown_raw();

        /// <summary>Доставка колбэков. Зовите каждый кадр или раз в секунду, с main thread.</summary>
        public static void Tick() => GW_Tick_raw();

        /// <summary>Текущее состояние SDK.</summary>
        public static State GetState() => GW_GetState_raw();

        /// <summary>Установлено ли DLC (из кэша; в офлайне — последнее известное значение).</summary>
        public static bool IsDlcInstalled(ulong dlcId) => GW_IsDlcInstalled_raw(dlcId);

        /// <summary>
        /// Разблокировать ачивку. Неблокирующе: событие в очередь, отправка фоном.
        /// Колбэк придёт в Tick() после подтверждения сервером.
        /// Если игру ни разу не запускал лаунчер, вернёт Result.NoLauncher — это норма.
        /// </summary>
        public static Result UnlockAchievement(string apiName)
        {
            IntPtr ptr = Utf8FromString(apiName);
            if (ptr == IntPtr.Zero) return Result.InvalidArgument;
            try { return GW_UnlockAchievement_raw(ptr); }
            finally { Marshal.FreeHGlobal(ptr); }
        }

        /// <summary>
        /// Прогресс по прогрессной ачивке (max_progress > 0). Сервер сам
        /// разблокирует при достижении цели. progress — абсолютное значение, не дельта.
        /// </summary>
        public static Result SetAchievementProgress(string apiName, uint progress)
        {
            IntPtr ptr = Utf8FromString(apiName);
            if (ptr == IntPtr.Zero) return Result.InvalidArgument;
            try { return GW_SetAchievementProgress_raw(ptr, progress); }
            finally { Marshal.FreeHGlobal(ptr); }
        }

        /// <summary>
        /// Регистрация колбэка на разблокировку. Можно до Init().
        /// Колбэк вызывается только внутри Tick() — на main thread, трогать Unity API можно.
        /// </summary>
        public static void SetAchievementCallback(AchievementCallback cb)
        {
            _managedCb = cb;
            if (_nativeCb == null) _nativeCb = OnNativeAchievement;
            GW_SetAchievementCallback_raw(_nativeCb, IntPtr.Zero);
        }
    }

    /// <summary>
    /// Облачные сохранения (спека cloud-saves §10). Автоматический режим не
    /// требует кода: SDK сам докачивает сейвы при старте сессии и заливает
    /// изменения в фоне. SyncNow() — ручной синк для момента, когда сейв
    /// гарантированно дописан (после сохранения, при выходе в меню).
    /// </summary>
    public static class Saves
    {
        /// <summary>
        /// Запросить немедленный синк сохранений. Неблокирующе: команда уходит
        /// в фоновый поток DLL. Повторный вызов во время идущего синка — no-op.
        /// В офлайне (Result.Ok) задача запомнится и выполнится при появлении сессии.
        /// </summary>
        public static Result SyncNow() => SDK.GW_SyncSaves_raw();
    }
}
