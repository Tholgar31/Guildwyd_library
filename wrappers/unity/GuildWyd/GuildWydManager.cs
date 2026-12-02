using UnityEngine;
using UnityEngine.Events;

namespace GuildWyd
{
    /// <summary>
    /// Жизненный цикл SDK в Unity: Awake → Init, Update → Tick, OnApplicationQuit → Shutdown.
    /// Повесьте на GameObject в первой сцене (например "GuildWyd"), больше трогать не нужно.
    /// Событие OnAchievementUnlocked можно связать с UI прямо в инспекторе.
    /// </summary>
    [AddComponentMenu("GuildWyd/GuildWyd Manager")]
    public class GuildWydManager : MonoBehaviour
    {
        static GuildWydManager _instance;

        [Header("Для сборок под лаунчер оставьте 0 — id даст env GW_GAME_ID")]
        [Tooltip("0 = game_id придёт от лаунчера. Явный id — только для локальной отладки без лаунчера.")]
        public ulong gameId = 0;

        [Header("Отладка")]
        public bool logStateChanges = true;

        /// <summary>Сработает при разблокировке ачивки (уже после подтверждения сервером).</summary>
        public UnityEvent<SDK.Achievement> OnAchievementUnlocked;

        SDK.State _lastState = SDK.State.Uninitialized;

        void Awake()
        {
            if (_instance != null)
            {
                Destroy(gameObject);
                return;
            }
            _instance = this;
            DontDestroyOnLoad(gameObject);

            SDK.SetAchievementCallback(a => OnAchievementUnlocked?.Invoke(a));

            var r = SDK.Init(gameId);
            if (r != SDK.Result.Ok && r != SDK.Result.InvalidArgument)
                Debug.LogWarning($"[GuildWyd] GW_Init: {r}");
            // InvalidArgument — нет game_id (запуск без лаунчера): норма, SDK просто выключен.
        }

        void Update()
        {
            SDK.Tick();

            if (logStateChanges)
            {
                var s = SDK.GetState();
                if (s != _lastState)
                {
                    Debug.Log($"[GuildWyd] состояние: {_lastState} → {s}");
                    _lastState = s;
                }
            }
        }

        void OnApplicationQuit()
        {
            SDK.Shutdown();
        }

        /// <summary>Доступ к статическому API из любого места: GuildWydManager.Unlock("first_blood").</summary>
        public static SDK.Result Unlock(string apiName) => SDK.UnlockAchievement(apiName);

        /// <summary>Прогресс прогрессной ачивки (абсолютное значение, не дельта).</summary>
        public static SDK.Result SetProgress(string apiName, uint progress) =>
            SDK.SetAchievementProgress(apiName, progress);

        /// <summary>Установлено ли DLC (из кэша).</summary>
        public static bool IsDlcInstalled(ulong dlcId) => SDK.IsDlcInstalled(dlcId);
    }
}
