package cz.k4.salamander

import android.content.SharedPreferences

/** Directories shown in one panel, for going back and forward. */
class History(private val limit: Int = 50) {
    private val visited = ArrayList<String>()
    private var at = -1

    /** The last ones first, each once and without the shown one. */
    val others get() = visited.asReversed().distinct().filter { it != visited.getOrNull(at) }

    fun add(path: String) {
        if (visited.getOrNull(at) == path) return
        // A step back or forward arrives here as well.
        for (next in listOf(at - 1, at + 1)) {
            if (next == wanted && visited.getOrNull(next) == path) {
                at = next
                wanted = null
                return
            }
        }
        wanted = null
        while (visited.size > at + 1) visited.removeAt(visited.size - 1)
        visited.add(path)
        if (visited.size > limit) visited.removeAt(0)
        at = visited.size - 1
    }

    private var wanted: Int? = null

    /** Where a step leads, or null. The step is made when the directory is shown. */
    fun step(delta: Int): String? {
        val path = visited.getOrNull(at + delta) ?: return null
        wanted = at + delta
        return path
    }
}

/** Ten numbered favourite directories. */
class HotFolders(private val preferences: SharedPreferences) {
    operator fun get(number: Int): String? = preferences.getString("hot$number", null)

    operator fun set(number: Int, path: String?) = preferences.edit().putString("hot$number", path).apply()

    val all get() = ORDER.mapNotNull { number -> this[number]?.let { number to it } }

    fun numberOf(path: String) = all.firstOrNull { it.second == path }?.first

    /** Saves `path` under the first free number; null when there is none. */
    fun add(path: String): Int? = numberOf(path) ?: ORDER.firstOrNull { this[it] == null }?.also { this[it] = path }

    private companion object {
        /** As on the keyboard. */
        val ORDER = (1..9) + 0
    }
}

/** `rwxr-x---` as an octal number; null when it is not known. */
fun octalOf(permissions: String): String? {
    if (permissions.length < 9) return null
    val letters = permissions.takeLast(9)
    return (0 until 3).joinToString("") { group ->
        val part = letters.substring(group * 3, group * 3 + 3)
        // `s` and `t` stand for x with a special bit, the capitals for the bit alone.
        val execute = part[2] in "xst"
        ((if (part[0] == 'r') 4 else 0) + (if (part[1] == 'w') 2 else 0) + (if (execute) 1 else 0)).toString()
    }
}
