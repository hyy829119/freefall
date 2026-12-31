"""Instant commands: a small multilingual grammar matched before any model call.

    open <app or folder>       -> open "<name>"
    scroll up|down [N]         -> scroll X Y 0 DY   (N notches of 3 lines, default 3)
    scroll down a [full] page | page down | scroll up 2 pages | half a page
                               -> scroll X Y 0 DY   (a page is 85% of the frame height)
    next tab | previous tab    -> press control+tab | press control+shift+tab
    zoom in | zoom out         -> press cmd+= | press cmd+-   (ctrl on Windows and Linux)
    find | open the find bar | go back | go forward | reload | new tab | undo
    (and Spanish: buscar en esta página, atrás, adelante, recargar, nueva pestaña, deshacer)
                               -> press cmd+f | cmd+[ | cmd+] | cmd+r | cmd+t | cmd+z
                                  (ctrl+f, alt+left, alt+right, ctrl+r, ctrl+t, ctrl+z off macOS)
                                  all but undo only in a known browser (is_browser)
    press <key chord>          -> press <chord>
    click | double click | right click   -> at the pointer
    type <text>                -> type "<text>"
    again | a little more      -> within 15 s of a scroll: the same scroll
                                  (a little more: half of it)
    another page | one more page -> the same scroll again within 15 s, else one page down

A match becomes ordinary command lines. The session runs them through the
safety gate and its mode (dry-run, background, drive) exactly like lines a
model wrote. Anything else, including a phrase that only looks like one of
these ("open the settings and turn on dark mode", "type a reply to Anna"),
returns None and goes to the model as before. No model, network or key is
needed for a match.
"""

from __future__ import annotations

import math
import re
import unicodedata
from dataclasses import dataclass
from pathlib import PureWindowsPath

from .act.keys import parse_combo
from .platforms import resolve_platform
from .commands import MAX_TYPE_CHARS, element_name, quote
from .commands import MAX_OPEN_CHARS as MAX_LINK_CHARS
from .elements import SECURE_ROLES
from .open_links import instant_link, link_error

REPEAT_WINDOW_S = 15.0
NOTCH_PX = 120  # one scroll notch: 3 lines of 40 px in screenshot space
LINE_PX = NOTCH_PX // 3
DEFAULT_NOTCHES = 3
MAX_NOTCHES = 30
MAX_OPEN_CHARS = 60
PAGE_FRACTION = 0.85  # a page: this much of the frame height, so a little context stays
MAX_PAGES = 10

# Words that make a phrase a task for the model rather than an instant command.
_TASKY = re.compile(
    r"\b(and|then|in|into|on|onto|to|with|for|from|at|about|after|before|until|so|that|which|if)\b|[,;:!?]", re.I
)
_ARTICLE = re.compile(r"^(a|an|the|my|some|this|that|new)\b", re.I)
_OPEN_NAME = re.compile(r"^[\w .'&+~/-]+$")
_POLITE = re.compile(r"^(?:please\s+|hey\s+freefall[,\s]+|freefall[,\s]+|can you\s+|could you\s+)+", re.I)
# For trailing words (also app, folder and key below), match only the last
# separator and strip the rest. On a miss, \s+ retries at every space in a run.
_PLEASE_SUFFIX = re.compile(r"\splease[.!]*$", re.I)
_SCROLL = re.compile(
    r"^scroll\s+(up|down)(?:\s+(?:by\s+)?(\d{1,3})(?:\s+(times|notches|steps|lines?))?|\s+(a\s+(?:little\s+)?bit|a\s+little|a\s+lot|more))?$",
)
_NUM = {"a": 1, "one": 1, "1": 1, "two": 2, "three": 3, "four": 4, "five": 5}
_PAGE_SCROLL = re.compile(
    r"^(?:scroll|go|move)\s+(up|down)\s+(?:by\s+)?"
    r"(?:(half)\s+(?:a\s+|of\s+a\s+)?|(a|one|two|three|four|five|\d{1,2})\s+(?:full\s+|whole\s+|entire\s+)?)"
    r"(?:page|screen)s?$",
    re.I,
)
_PAGE_KEY = re.compile(r"^page\s+(up|down)$", re.I)
_ANOTHER_PAGE = re.compile(r"^(?:another|one\s+more|next)\s+(?:full\s+)?(?:page|screen)$|^another(?:\s+one)?$", re.I)
_TAB = re.compile(r"^(?:(?:go|switch)\s+to\s+)?(?:the\s+)?(next|previous|prev)\s+tab$", re.I)
# Exact Mandarin dictation only. Reuse the same platform and browser checks.
_ZH_COMMANDS = {
    "向下滚动": "scroll down",
    "向上滚动": "scroll up",
    "往下滚": "scroll down",
    "往上滚": "scroll up",
    "往下划一点": "scroll down a little",
    "往下滚一点": "scroll down a little",
    "向下滚一点": "scroll down a little",
    "往上划一点": "scroll up a little",
    "往上滚一点": "scroll up a little",
    "向上滚一点": "scroll up a little",
    "向下翻页": "page down",
    "向上翻页": "page up",
    "往下翻页": "page down",
    "往上翻页": "page up",
    "往下翻一页": "page down",
    "往上翻一页": "page up",
    "再滚一次": "again",
    "继续滚动": "again",
    "继续滚": "again",
    "再滚一点": "a little more",
    "下一个标签页": "next tab",
    "上一个标签页": "previous tab",
    "关闭标签页": "close tab",
    "关掉标签页": "close tab",
    "关闭当前标签页": "close tab",
    "关掉当前标签页": "close tab",
    "聚焦地址栏": "focus address bar",
    "定位地址栏": "focus address bar",
    "放大": "zoom in",
    "缩小": "zoom out",
    "在本页查找": "find",
    "页面内查找": "find",
    "刷新页面": "reload",
    "刷新": "reload",
    "重新加载": "reload",
    "后退": "go back",
    "返回上一页": "go back",
    "前进一页": "go forward",
    "新建标签页": "new tab",
    "新建一个标签页": "new tab",
    "开一个新标签页": "new tab",
    "开个新标签页": "new tab",
    "打开新标签页": "new tab",
    "打开新建标签页": "new tab",
    "撤销": "undo",
    "重做": "redo",
    "剪切": "cut",
    "复制": "copy",
    "拷贝": "copy",
    "粘贴": "paste",
    "全选": "select all",
    "保存": "save",
    "换行": "press return",
    "换一行": "press return",
    "再换行": "press return",
    "回车": "press return",
    "按回车": "press return",
    "按一下回车": "press return",
    "敲回车": "press return",
    "空格": "press space",
    "按空格": "press space",
    "退格": "press backspace",
    "按退格": "press backspace",
    "删一个字": "press backspace",
    "删除一个字": "press backspace",
    "删掉一个字": "press backspace",
    "切换窗口": "switch window",
    "点击": "click",
    "点一下": "click",
    "双击": "double click",
    "右键": "right click",
    "右键点击": "right click",
    "调大音量": "volume up",
    "增大音量": "volume up",
    "音量加大": "volume up",
    "音量加": "volume up",
    "声音大一点": "volume up",
    "大声一点": "volume up",
    "调小音量": "volume down",
    "减小音量": "volume down",
    "降低音量": "volume down",
    "音量减小": "volume down",
    "音量减": "volume down",
    "声音小一点": "volume down",
    "小声一点": "volume down",
    "静音": "mute",
    "取消静音": "mute",
    "关闭声音": "mute",
    "关掉声音": "mute",
}
_ZH_POLITE_LEAD = re.compile(r"^(?:请(?:帮我)?|帮我|麻烦(?:帮我)?|给我)")
_ZH_TASKY = re.compile(
    r"(?:然后|并且|并|再|接着|去|把|给|里|中|搜索|查找|找一下|输入|打字|写入|填写|发送|发给|点击|点开|"
    r"看看|播放|登录|购买|下单|下载|安装|卸载|删除|修改|编辑|[，,；;？?！!：:])"
)
_ZH_TYPE = re.compile(r"^(?:输入(?!法)|打字(?!机)|写入)(.*)$")
_ZH_TYPE_TASKY = re.compile(
    r"(?:然后|并且|接着|之后|搜索|查找|找一下|点击|点开|打开|关闭|保存|发送|发给|提交|登录|"
    r"换行|回车|删除|清空|购买|下单|全选|复制|粘贴|退格|剪切|撤销|重做|新建|切换|最小化|最大化|"
    r"[再并](?:去|把|点|按|输|写|切|退|选|复|粘|滚|翻|换|开|关|保|发|提|搜|查|删)|[？?；;])"
)
_ZH_TYPE_PLACEHOLDER = re.compile(
    r"^(?:一?[个段句行篇条份]|这个|那个|你的|我的|一些|什么|内容|文字|文本|密码|账号|用户名|验证码|"
    r"网址|地址|链接|邮箱|手机号|电话|名字|姓名|标题|文件名|关键词|关键字|日期|时间|"
    r"不了|不上|不动|不行|失败|错误|有误|完毕|完成|好了|框|栏|区|位置|模式|状态|"
    r"到|进|在|给|把|向|往|文档|文件|表格|笔记)"
)
_ZH_OPEN = re.compile(r"^(?:打开|启动)(?:一下)?\s*(.+)$")
_ZH_OPEN_MODAL_TAIL = re.compile(r"(?:(?<!贴)(?<!唱)吧|[啊呀呢嘛哦噢啦])+$")
_ZH_OPEN_INDEF_LEAD = re.compile(r"^(?:一个|个(?!性|人))")
_ZH_OPEN_NEW_LEAD = re.compile(
    r"^(?:一?个)?(?:新的|新建|新(?:窗口|标签页|文档|文件|页面|记事本|浏览器|表格|演示|幻灯片))"
)
_ZH_OPEN_DOC_TAIL = (
    "文档",
    "文件",
    "文件夹",
    "目录",
    "表格",
    "工作簿",
    "幻灯片",
    "演示文稿",
    "页面",
    "网页",
    "标签页",
    "窗口",
    "照片",
    "图片",
    "视频",
    "笔记",
    "邮件",
)
# Folder/library aliases that open the OS folder when spoken directly ("打开文档",
# "打开图片"), but mean "open a document/image/..." for the planner when prefixed
# by an indefinite classifier ("打开一个文档", "打开个图片").
_ZH_FOLDER_ALIAS_KEYS = frozenset(
    {
        "桌面",
        "下载",
        "下载文件夹",
        "文档",
        "我的文档",
        "图片",
        "音乐",
        "视频",
        "主目录",
        "用户目录",
        "此电脑",
        "我的电脑",
        "计算机",
        "回收站",
    }
)
_EN_OPEN_DOC_TAIL = re.compile(
    r"\b(?:document|doc|file|spreadsheet|sheet|worksheet|workbook|presentation|slides?|deck|pdf)\b$",
    re.I,
)
_ZH_DRIVE = re.compile(r"^(?:打开|进入)?\s*([a-zA-Z])\s*盘$")
_EN_DRIVE = re.compile(r"^open\s+(?:(?:the\s+)?([a-zA-Z])\s+drive|drive\s+([a-zA-Z])|([a-zA-Z]):\\?)$", re.I)
_ZH_FIND_FILE = re.compile(
    r"^(?:用\s*everything\s*搜索|everything\s*搜索|搜索文件|查找文件|找文件|本地搜索(?:文件)?)\s*[:：]?\s*(.+)$",
    re.I,
)
_EN_FIND_FILE = re.compile(
    r"^(?:(?:find|search)\s+files?(?:\s+(?:named|for))?|search\s+everything\s+for|everything\s+search)\s+(.+)$",
    re.I,
)
_FILE_SEARCH_UNSAFE = re.compile(r"[:;|&`$><\r\n\x00-\x1f]")

# Canonical Windows / cross-platform target aliases (all colon-free so wire URI
# scheme validation in open_links.py stays strictly intact).
_OPEN_ALIASES: dict[str, str] = {
    # Known folders & shell views
    "桌面": "Desktop",
    "下载": "Downloads",
    "下载文件夹": "Downloads",
    "文档": "Documents",
    "我的文档": "Documents",
    "图片": "Pictures",
    "音乐": "Music",
    "视频": "Videos",
    "主目录": "Home",
    "用户目录": "Home",
    "此电脑": "This PC",
    "我的电脑": "This PC",
    "计算机": "This PC",
    "this pc": "This PC",
    "my computer": "This PC",
    "回收站": "Recycle Bin",
    "recycle bin": "Recycle Bin",
    # Popular websites (HTTPS only)
    "b站": "https://www.bilibili.com",
    "哔哩哔哩": "https://www.bilibili.com",
    "bilibili": "https://www.bilibili.com",
    "百度": "https://www.baidu.com",
    "baidu": "https://www.baidu.com",
    "必应": "https://www.bing.com",
    "bing": "https://www.bing.com",
    "谷歌": "https://www.google.com",
    "google": "https://www.google.com",
    "github": "https://github.com",
    "youtube": "https://www.youtube.com",
    "油管": "https://www.youtube.com",
    "知乎": "https://www.zhihu.com",
    "zhihu": "https://www.zhihu.com",
    "微博": "https://weibo.com",
    "weibo": "https://weibo.com",
    "抖音": "https://www.douyin.com",
    "douyin": "https://www.douyin.com",
    "淘宝": "https://www.taobao.com",
    "taobao": "https://www.taobao.com",
    "京东": "https://www.jd.com",
    "jd": "https://www.jd.com",
    "小红书": "https://www.xiaohongshu.com",
    "xiaohongshu": "https://www.xiaohongshu.com",
    # 40+ Windows Settings pages & safe system utilities (allowlisted in open_target.rs)
    "蓝牙设置": "Bluetooth settings",
    "蓝牙": "Bluetooth settings",
    "bluetooth settings": "Bluetooth settings",
    "wifi设置": "Wi-Fi settings",
    "wi-fi设置": "Wi-Fi settings",
    "无线网络设置": "Wi-Fi settings",
    "wifi settings": "Wi-Fi settings",
    "wi-fi settings": "Wi-Fi settings",
    "网络设置": "Network settings",
    "网络和internet": "Network settings",
    "network settings": "Network settings",
    "声音设置": "Sound settings",
    "音频设置": "Sound settings",
    "sound settings": "Sound settings",
    "audio settings": "Sound settings",
    "显示设置": "Display settings",
    "屏幕设置": "Display settings",
    "display settings": "Display settings",
    "通知设置": "Notifications settings",
    "notifications settings": "Notifications settings",
    "电源设置": "Power settings",
    "电池设置": "Power settings",
    "电源和电池": "Power settings",
    "power settings": "Power settings",
    "battery settings": "Power settings",
    "存储设置": "Storage settings",
    "磁盘空间": "Storage settings",
    "storage settings": "Storage settings",
    "系统更新": "Windows Update",
    "windows更新": "Windows Update",
    "windows update": "Windows Update",
    "应用管理": "Apps settings",
    "已安装应用": "Apps settings",
    "apps settings": "Apps settings",
    "installed apps": "Apps settings",
    "默认应用": "Default apps",
    "default apps": "Default apps",
    "启动项": "Startup apps",
    "开机启动": "Startup apps",
    "startup apps": "Startup apps",
    "个性化设置": "Personalization settings",
    "主题设置": "Personalization settings",
    "personalization settings": "Personalization settings",
    "壁纸设置": "Background settings",
    "背景设置": "Background settings",
    "background settings": "Background settings",
    "颜色设置": "Colors settings",
    "深色模式设置": "Colors settings",
    "colors settings": "Colors settings",
    "任务栏设置": "Taskbar settings",
    "taskbar settings": "Taskbar settings",
    "锁屏设置": "Lock screen settings",
    "lock screen settings": "Lock screen settings",
    "日期和时间": "Date and time",
    "时间设置": "Date and time",
    "date and time": "Date and time",
    "语言设置": "Language settings",
    "区域和语言": "Language settings",
    "language settings": "Language settings",
    "输入法设置": "Typing settings",
    "键盘设置": "Typing settings",
    "typing settings": "Typing settings",
    "鼠标设置": "Mouse settings",
    "mouse settings": "Mouse settings",
    "触摸板设置": "Touchpad settings",
    "touchpad settings": "Touchpad settings",
    "打印机设置": "Printers settings",
    "打印机和扫描仪": "Printers settings",
    "printers settings": "Printers settings",
    "隐私设置": "Privacy settings",
    "privacy settings": "Privacy settings",
    "麦克风隐私": "Microphone privacy",
    "麦克风权限": "Microphone privacy",
    "microphone privacy": "Microphone privacy",
    "摄像头隐私": "Camera privacy",
    "相机权限": "Camera privacy",
    "camera privacy": "Camera privacy",
    "定位设置": "Location privacy",
    "位置隐私": "Location privacy",
    "location privacy": "Location privacy",
    "windows安全中心": "Windows Security",
    "安全中心": "Windows Security",
    "windows security": "Windows Security",
    "代理设置": "Proxy settings",
    "proxy settings": "Proxy settings",
    "vpn设置": "VPN settings",
    "vpn settings": "VPN settings",
    "热点设置": "Mobile hotspot",
    "移动热点": "Mobile hotspot",
    "mobile hotspot": "Mobile hotspot",
    "飞行模式设置": "Airplane mode",
    "飞行模式": "Airplane mode",
    "airplane mode": "Airplane mode",
    "辅助功能": "Accessibility settings",
    "无障碍设置": "Accessibility settings",
    "accessibility settings": "Accessibility settings",
    "关于本机": "About PC",
    "about pc": "About PC",
    "账户设置": "Account settings",
    "account settings": "Account settings",
    "多任务设置": "Multitasking settings",
    "multitasking settings": "Multitasking settings",
    "剪贴板设置": "Clipboard settings",
    "clipboard settings": "Clipboard settings",
    "远程桌面设置": "Remote desktop settings",
    "remote desktop settings": "Remote desktop settings",
    "开发者选项": "Developer settings",
    "开发人员设置": "Developer settings",
    "developer settings": "Developer settings",
    "夜间模式设置": "Night light settings",
    "night light settings": "Night light settings",
    "任务管理器": "Task Manager",
    "task manager": "Task Manager",
    "控制面板": "Control Panel",
    "control panel": "Control Panel",
    "设备管理器": "Device Manager",
    "device manager": "Device Manager",
    "磁盘管理": "Disk Management",
    "disk management": "Disk Management",
    "服务管理": "Services",
    "系统服务": "Services",
    "系统信息": "System Information",
    "system information": "System Information",
    "截图工具": "Snipping Tool",
    "snipping tool": "Snipping Tool",
    # Common cross-platform Chinese app names whose OS/shortcut names are English
    "谷歌浏览器": "Google Chrome",
    "chrome浏览器": "Google Chrome",
    "google浏览器": "Google Chrome",
    "谷歌chrome": "Google Chrome",
    "火狐浏览器": "Firefox",
    "火狐": "Firefox",
    "微软浏览器": "Microsoft Edge",
    "edge浏览器": "Microsoft Edge",
    "微软edge": "Microsoft Edge",
    "勇敢浏览器": "Brave",
    "brave浏览器": "Brave",
    "资源管理器": "File Explorer",
    "文件管理器": "File Explorer",
    "应用商店": "Microsoft Store",
    "微软商店": "Microsoft Store",
}
_ZOOM = re.compile(r"^zoom\s+(in|out)$", re.I)
_CLICK = re.compile(r"^(?:(double|right)[\s-]+)?click(?:\s+(?:here|there|it|that))?$", re.I)
# Common app shortcuts, English and Spanish, by exact phrasing only: anything
# longer ("find Jev on this page", "go back to the inbox") goes to the model.
# Each is one key chord, so nothing is typed and no text field is involved.
_SHORTCUT_PHRASES = {
    "find": (
        r"find|find\s+(?:on|in)\s+(?:this\s+|the\s+)?page|(?:open|show)\s+(?:the\s+)?find(?:\s+bar)?"
        r"|search\s+(?:on\s+)?(?:this|the)\s+page"
        r"|abr[ea]\s+(?:la\s+)?barra\s+de\s+b[uú]squeda|buscar\s+en\s+(?:la|esta)\s+p[aá]gina"
    ),
    "back": r"(?:go\s+)?back|go\s+back\s+a\s+page|(?:ir\s+)?atr[aá]s|vuelve\s+atr[aá]s|volver(?:\s+atr[aá]s)?|regresar",
    "forward": r"go\s+forward|(?:ir\s+)?adelante|avanzar",  # a bare "forward" could mean an email
    "reload": (
        r"(?:reload|refresh)(?:\s+(?:the|this)\s+page)?"
        r"|(?:recarga|recargar|actualiza|actualizar)(?:\s+(?:la|esta)\s+p[aá]gina)?"
    ),
    "new_tab": r"(?:open\s+)?(?:a\s+)?new\s+tab|(?:abr[ea]\s+)?(?:una\s+)?nueva\s+pesta[nñ]a",
    "close_tab": r"close\s+(?:this\s+|the\s+)?tab",
    "address_bar": r"(?:focus|select)\s+(?:the\s+)?address\s+bar",
    "undo": r"undo(?:\s+(?:that|it|this))?|deshac(?:er|e)(?:\s+eso)?",
    "redo": r"redo(?:\s+(?:that|it|this))?",
    "cut": r"cut(?:\s+(?:that|it|this))?",
    "copy": r"copy(?:\s+(?:that|it|this))?",
    "paste": r"paste(?:\s+(?:that|it|this))?",
    "select_all": r"select\s+all",
    "save": r"save(?:\s+(?:this|the\s+file))?",
    "switch_window": r"switch\s+(?:window|windows|app|apps)",
    "volume_up": r"(?:turn\s+up\s+(?:the\s+)?volume|turn\s+(?:the\s+)?volume\s+up|volume\s+up|louder)",
    "volume_down": r"(?:turn\s+down\s+(?:the\s+)?volume|turn\s+(?:the\s+)?volume\s+down|volume\s+down|quieter)",
    "mute": r"(?:mute(?:\s+(?:volume|audio|sound))?|unmute)",
}
_SHORTCUT = re.compile("^(?:" + "|".join(f"(?P<{name}>{rx})" for name, rx in _SHORTCUT_PHRASES.items()) + ")$", re.I)
# These keys mean something else outside a browser: cmd+r is Run in Xcode and
# Reply in Mail, cmd+[ outdents in code editors, cmd+t opens the Fonts panel
# in Mail, cmd+f finds in the source, not on a page. They run locally only
# when the app input goes to is a known browser; anywhere else (or when the
# brain does not know the app) the phrase goes to the model. Undo is global.
BROWSER_ONLY = frozenset({"find", "back", "forward", "reload", "new_tab", "close_tab", "address_bar"})
# Browser app names as the clients report them (macOS localizedName, the
# Windows and Linux target's name), lowercased, without ".exe".
_BROWSER_NAMES = frozenset(
    {
        "chrome",
        "msedge",
        "edge",
        "arc",
        "orion",
        "zen",
        "zen browser",
        "duckduckgo",
        "librewolf",
        "waterfox",
        "floorp",
        "vivaldi",
        "sigmaos",
        "dia",
        "comet",
        "thorium",
        "yandex",
        "whale",
        "naver whale",
        "epiphany",
        "gnome web",
        "konqueror",
    }
)
# Families with channels and editions: "Google Chrome Canary", "Firefox
# Developer Edition", "Safari Technology Preview", "Microsoft Edge Beta".
_BROWSER_FAMILY = (
    r"(?:google\s+chrome|chromium|microsoft\s+edge|mozilla\s+firefox|firefox|safari|brave(?:\s+browser)?|opera)"
)
_BROWSER_DISPLAY_NAME = re.compile(_BROWSER_FAMILY + r"(?:\s.*)?")


def is_notepad(app: str | None, *, platform: str | None = None) -> bool:
    """True when `app` is Windows Notepad (where Ctrl+N opens a new tab and Ctrl+W closes it)."""
    if not isinstance(app, str) or resolve_platform(platform) != "windows":
        return False
    name = app.strip().lower()
    if "\\" in name or "/" in name:
        if name.endswith(("\\", "/")):
            return False
        path = PureWindowsPath(name)
        if not path.is_absolute() or path.suffix != ".exe":
            return False
        name = path.name
    name = name.removesuffix(".exe").strip()
    return name in {"notepad", "windows notepad", "记事本"}


def is_browser(app: str | None, *, platform: str | None = None) -> bool:
    """True when `app` (a reported or target app name) is a known web browser."""
    if not isinstance(app, str):
        return False
    name = app.strip().lower()
    windows = resolve_platform(platform) == "windows"
    if "\\" in name or "/" in name:
        if name.endswith(("\\", "/")):
            return False
        path = PureWindowsPath(name)
        if not windows or not path.is_absolute() or path.suffix != ".exe":
            return False
        name = path.name
    if windows and name.endswith(".exe"):
        # A Windows target can be a basename or a full path (#1256). Only display
        # names allow edition suffixes, or Firefox Helper.exe would match.
        stem = name.removesuffix(".exe")
        return stem in _BROWSER_NAMES or bool(re.fullmatch(_BROWSER_FAMILY, stem))
    name = name.removesuffix(".exe").strip()
    return name in _BROWSER_NAMES or bool(_BROWSER_DISPLAY_NAME.fullmatch(name))


def _shortcut_keys(name: str, platform: str | None) -> tuple[str, ...]:
    mac = resolve_platform(platform) == "macos"
    if name == "back":
        return ("cmd", "[") if mac else ("alt", "left")
    if name == "forward":
        return ("cmd", "]") if mac else ("alt", "right")
    if name == "switch_window":
        return ("cmd", "tab") if mac else ("alt", "tab")
    if name == "volume_up":
        return ("volumeup",)
    if name == "volume_down":
        return ("volumedown",)
    if name == "mute":
        return ("mute",)
    if name == "redo":
        return ("cmd", "shift", "z") if mac else ("control", "y")
    key = {
        "find": "f",
        "reload": "r",
        "new_tab": "t",
        "close_tab": "w",
        "address_bar": "l",
        "undo": "z",
        "cut": "x",
        "copy": "c",
        "paste": "v",
        "select_all": "a",
        "save": "s",
    }[name]
    return ("cmd" if mac else "control", key)


def _clean_file_search_query(raw: str) -> str | None:
    q = raw.strip().strip("。！!？?")
    quoted = _quoted(q)
    if quoted is not None:
        q = quoted
    q = " ".join(q.split())
    if (
        not q
        or len(q) > 60
        or _FILE_SEARCH_UNSAFE.search(q)
        or not q.isprintable()
        or any(tok.startswith(("-", "/")) for tok in q.split())
        or any(w in q for w in ("然后", "并且", "并打开", "再打开", "并发送", "并删除"))
    ):
        return None
    return q


def _match_open_alias(name: str) -> str | None:
    key = " ".join(name.strip().split()).lower()
    return _OPEN_ALIASES.get(key)


_REPEAT = re.compile(
    r"^(?:(again|once\s+more|one\s+more\s+time|keep\s+going|keep\s+scrolling|scroll\s+more|more)"
    r"|((?:a\s+)?(?:little|tiny|bit|wee)(?:\s+bit)?\s+more))$",
    re.I,
)


class InstantError(ValueError):
    """A matched command that cannot run here; the message is for the user."""


@dataclass(frozen=True)
class Intent:
    kind: str  # open | scroll | press | click | type | repeat
    text: str = ""  # open: the name; type: the text
    keys: tuple[str, ...] = ()
    dx: int = 0
    dy: int = 0
    button: str = "left"
    count: int = 1
    scale: float = 1.0  # repeat: 1 = again, 0.5 = a little more
    pages: float = 0.0  # scroll: signed pages (down > 0); plan() turns it into pixels of the frame


def _quoted(s: str) -> str | None:
    s = s.strip()
    if len(s) >= 2 and s[0] == s[-1] and s[0] in "\"'“":
        return s[1:-1]
    if len(s) >= 2 and s[0] == "“" and s[-1] == "”":
        return s[1:-1]
    return None


def _repeat(last_scroll, now: float | None, app: str | None) -> tuple[int, int] | None:
    """(dx, dy) of the scroll "again" repeats, or None when there is none to repeat.

    A repeat is the same scroll in the same app: a scroll that ran in another
    app is not what the user means by "again" once a different window has
    input, so it goes to the planner, which looks at the screen. A session
    that does not report the app keeps the plain 15 s window (both unknown).
    """
    if last_scroll is None or now is None:
        return None
    t, dx, dy, *rest = last_scroll
    if not (0 <= now - t <= REPEAT_WINDOW_S and (dx or dy)):
        return None
    was = rest[0] if rest else None
    if isinstance(was, str) and isinstance(app, str) and not same_app(was, app):
        return None
    return dx, dy


def same_app(a: str, b: str) -> bool:
    """Two reports of one app: the client names it the same way each time, and
    a trailing .app does not make it another app."""
    return a.strip().casefold().removesuffix(".app") == b.strip().casefold().removesuffix(".app")


def match(
    text: str,
    *,
    last_scroll: tuple[float, int, int] | tuple[float, int, int, str | None] | None = None,
    now: float | None = None,
    platform: str | None = None,
    app: str | None = None,
) -> Intent | None:
    """The instant command `text` asks for, or None (send it to the model).

    `last_scroll` is (time, dx, dy[, app]) of the last scroll that ran in this
    session; "again" and "a little more" match only within 15 s of it, and only
    while the same app has input (see `_repeat`).
    `platform` (session.create; None: the brain's own OS): zoom uses ctrl off macOS.
    `app` is the app input goes to (the target app, else the frontmost app
    the client reports; None: unknown). Find, back, forward, reload and new
    tab match only when it is a known browser (BROWSER_ONLY).
    """
    if not isinstance(text, str) or "\n" in text.strip() or len(text) > MAX_TYPE_CHARS + 16:
        return None
    # Do this before stripping sentence punctuation: a final dot or ! may
    # belong to the address. Keep multi-part requests on the planner path.
    request = _POLITE.sub("", text.strip())
    if please := _PLEASE_SUFFIX.search(request):
        request = request[: please.start()].rstrip().removesuffix(",")
    if match_open := re.fullmatch(r"open\s+(.+)", request, re.I):
        rest = match_open[1]
        quoted = _quoted(rest)
        if quoted is not None or not any(c.isspace() for c in rest):
            if link := instant_link(quoted or rest):
                return Intent("open", text=link)
    s = request.replace("’", "'").rstrip(" .!").strip()
    zh_clean = _ZH_POLITE_LEAD.sub("", s.rstrip("。！!").strip()).strip()
    zh_mapped = False
    if zh_clean in _ZH_COMMANDS:
        s = _ZH_COMMANDS[zh_clean]
        zh_mapped = True
    elif (mapped := _ZH_COMMANDS.get(s.removesuffix("。"))) is not None:
        s = mapped
        zh_mapped = True
    if not s:
        return None
    # Deterministic local file search (routed through SafetyGate as `open "findfile <query>"`).
    if m_find := ((not zh_mapped and _ZH_FIND_FILE.match(zh_clean)) or _EN_FIND_FILE.match(s)):
        if query := _clean_file_search_query(m_find.group(1)):
            return Intent("open", text=f"findfile {query}")
        return None
    # Drive letters: "打开D盘", "open D drive", "open drive D", "open D:" -> colon-free "D drive".
    if m_drive := ((not zh_mapped and _ZH_DRIVE.match(zh_clean)) or _EN_DRIVE.match(s)):
        letter = next(g for g in m_drive.groups() if g).upper()
        return Intent("open", text=f"{letter} drive")
    # Chinese single-clause dictation `输入 <text>` / `写入 <text>` / `打字 <text>`,
    # mirroring English `type <text>` while routing multi-step or placeholder requests to the planner.
    if not zh_mapped and (m_zh_type := _ZH_TYPE.match(zh_clean)):
        raw_tail = m_zh_type.group(1).strip()
        if raw_tail.startswith("一下"):
            raw_tail = raw_tail.removeprefix("一下").strip()
        raw_body = raw_tail.lstrip(" \t:：,，").strip()
        if not raw_body:
            return None
        q = _quoted(raw_body)
        if q is not None:
            body = q
        else:
            if _ZH_TYPE_TASKY.search(raw_body) or _ZH_TYPE_PLACEHOLDER.match(raw_body):
                return None
            body = raw_body
        if not body or len(body) > MAX_TYPE_CHARS or "\n" in body or not body.isprintable():
            return None
        return Intent("type", text=body)
    # Chinese single-target `打开 <target>` / `启动 <target>` (strict multi-clause guard).
    if not zh_mapped and (m_zh_open := _ZH_OPEN.match(zh_clean)):
        raw_target = _ZH_OPEN_MODAL_TAIL.sub("", m_zh_open.group(1).strip()).strip()
        raw_target = raw_target.lstrip(" \t:：,，").strip()
        if (quoted_target := _quoted(raw_target)) is not None:
            raw_target = quoted_target.strip()
        raw_target = raw_target.removesuffix("一下").removesuffix("软件").removesuffix("应用").strip()
        # "打开一个新的记事本" / "打开一个新记事本" / "打开新建标签页" asks for a fresh
        # document/window (not merely focusing an existing app): route to the planner.
        if _ZH_OPEN_NEW_LEAD.match(raw_target):
            return None
        if raw_target and (alias := _match_open_alias(raw_target)):
            return Intent("open", text=alias)
        stripped_target = _ZH_OPEN_INDEF_LEAD.sub("", raw_target).strip()
        had_indef = stripped_target != raw_target
        raw_target = stripped_target
        if raw_target:
            if had_indef and raw_target.lower() in _ZH_FOLDER_ALIAS_KEYS:
                return None
            if alias := _match_open_alias(raw_target):
                return Intent("open", text=alias)
            if not _ZH_TASKY.search(raw_target):
                if link := instant_link(raw_target):
                    return Intent("open", text=link)
                if (
                    len(raw_target) <= MAX_OPEN_CHARS
                    and len(raw_target.split()) <= 3
                    and _OPEN_NAME.match(raw_target)
                    and raw_target not in {"它", "这个", "那个", "页面", "网页", "窗口", "标签页", "新标签页"}
                    and not raw_target.endswith(_ZH_OPEN_DOC_TAIL)
                    and not raw_target.startswith(("这", "那", "我的", "当前", "上面", "下面", "另"))
                ):
                    return Intent("open", text=raw_target)
        return None
    low = s.lower()
    # Split the verb on any whitespace run, not just a literal space: pasted
    # or dictated text may carry a tab or nonbreaking space after the verb
    # ("press\tcmd+t"), which must not send the command to the model (#422).
    verb_match = re.match(r"^(\S+)(?:\s+(.*))?$", s, re.S)
    if verb_match is None:
        return None
    verb = verb_match.group(1).lower()
    rest = (verb_match.group(2) or "").strip()

    # Quoted words are text to act on, never a shortcut ("search 'undo'").
    if not any(q in s for q in "\"'“”‘«»"):
        m = _SHORTCUT.match(low.lstrip("¡¿").strip())
        if m and m.lastgroup:
            if m.lastgroup in ("new_tab", "close_tab") and is_notepad(app, platform=platform):
                keys = ("control", "n") if m.lastgroup == "new_tab" else ("control", "w")
                return Intent("press", keys=keys)
            if m.lastgroup in BROWSER_ONLY and not is_browser(app, platform=platform):
                # Not here, and not as anything else either: "open the find
                # bar" must not become `open "find bar"`.
                return None
            return Intent("press", keys=_shortcut_keys(m.lastgroup, platform))

    if verb == "type" and rest:
        q = _quoted(rest)
        if q is not None:
            body = q
        else:
            # Unquoted: literal text only when it does not read like a task
            # ("type a reply to Anna" goes to the model; quote it to type it).
            body = rest
            if _ARTICLE.match(body) or _TASKY.search(body):
                return None
        if not body or len(body) > MAX_TYPE_CHARS or "\n" in body or not body.isprintable():
            return None
        return Intent("type", text=body)

    if verb == "open" and rest:
        name = re.sub(r"^(the|my)\s+", "", rest, flags=re.I).strip()
        name = re.sub(r"\s(app|application)$", "", name, flags=re.I).strip()
        name = re.sub(r"\sfolder$", "", name, flags=re.I).strip()
        if alias := _match_open_alias(name):
            return Intent("open", text=alias)
        if (
            not name
            or len(name) > MAX_OPEN_CHARS
            or len(name.split()) > 4
            or not _OPEN_NAME.match(name)
            or _ARTICLE.match(name)
            or _TASKY.search(name)
            or _EN_OPEN_DOC_TAIL.search(name)
            or name.lower()
            in {"tab", "window", "it", "this", "that", "up", "a new tab", "new tab", "folder", "directory"}
        ):
            return None
        return Intent("open", text=name)

    m = _SCROLL.match(low)
    if m:
        sign = 1 if m.group(1) == "down" else -1
        count = DEFAULT_NOTCHES
        if m.group(2):
            count = int(m.group(2))
            if not 1 <= count <= MAX_NOTCHES:
                return None
        elif m.group(4):
            word = m.group(4)
            count = 8 if "lot" in word else DEFAULT_NOTCHES if word == "more" else 1
        unit = LINE_PX if m.group(3) in ("line", "lines") else NOTCH_PX
        return Intent("scroll", dy=sign * count * unit)

    m = _PAGE_SCROLL.match(low)
    if m:
        sign = 1 if m.group(1) == "down" else -1
        if m.group(2):
            return Intent("scroll", pages=sign * 0.5)
        n = _NUM.get(m.group(3)) or int(m.group(3))
        if not 1 <= n <= MAX_PAGES:
            return None
        return Intent("scroll", pages=float(sign * n))

    m = _PAGE_KEY.match(low)
    if m:
        return Intent("scroll", pages=1.0 if m.group(1) == "down" else -1.0)

    if _ANOTHER_PAGE.match(low):
        repeat = _repeat(last_scroll, now, app)
        if repeat is not None:
            return Intent("repeat", dx=repeat[0], dy=repeat[1])
        if low.startswith("another") and "page" not in low and "screen" not in low:
            return None  # a bare "another" means nothing without a scroll just before
        return Intent("scroll", pages=1.0)

    m = _TAB.match(low)
    if m:
        keys = ("control", "tab") if m.group(1) == "next" else ("control", "shift", "tab")
        return Intent("press", keys=keys)

    m = _ZOOM.match(low)
    if m:
        shortcut = "cmd" if resolve_platform(platform) == "macos" else "control"  # ctrl on Windows and Linux
        return Intent("press", keys=(shortcut, "=") if m.group(1) == "in" else (shortcut, "-"))

    if verb == "press" and rest:
        chord = re.sub(r"^(the\s+)", "", rest, flags=re.I)
        chord = re.sub(r"\s(key|keys)$", "", chord, flags=re.I).strip()
        words = chord.replace("+", " ").split()
        if not words or len(words) > 5:
            return None
        keys = parse_combo("+".join(words), platform=platform)
        if keys is None:
            return None
        return Intent("press", keys=tuple(keys))

    m = _CLICK.match(low)
    if m:
        modifier = m.group(1)
        if modifier == "double":
            return Intent("click", count=2)
        if modifier == "right":
            return Intent("click", button="right")
        return Intent("click")

    m = _REPEAT.match(low)
    if m and (repeat := _repeat(last_scroll, now, app)) is not None:
        return Intent("repeat", dx=repeat[0], dy=repeat[1], scale=0.5 if m.group(2) else 1.0)
    return None


PRESSABLE_ROLES = frozenset(
    {
        "AXButton",
        "AXCheckBox",
        "AXRadioButton",
        "AXMenuItem",
        "AXMenuButton",
        "AXPopUpButton",
        "AXLink",
        "AXTab",
        "AXDisclosureTriangle",
        # The Windows and Linux clients' roles (elements.ACTIONABLE).
        "button",
        "link",
        "tab",
        "menuitem",
        "checkbox",
        "radio",
    }
)
_CHROME_NAMES = frozenset({"WindowSharingSessionButton"})


def is_chrome(el: dict) -> bool:
    return any(el.get(k) in _CHROME_NAMES for k in ("title", "label", "id"))


def _same_name(name: str) -> str:
    """A name as it is compared: NFC, case-folded, one space between words,
    without a trailing ellipsis ("Save…" is what "save" names)."""
    s = " ".join(unicodedata.normalize("NFC", name).casefold().split())
    return s.removesuffix("…").removesuffix("...").rstrip()


def named_control(table, name: str) -> int | None:
    """The id of the one pressable control called `name` in `table`, or None."""
    if table is None or table.truncated or not name:
        return None
    want = _same_name(name)
    if not want:
        return None
    elements = {n: el for n, el in table.elements.items() if not is_chrome(el)}
    hits = [
        (n, el)
        for n, el in elements.items()
        if el.get("role") in PRESSABLE_ROLES and _same_name(element_name(el)) == want
    ]
    hidden = any(_same_name(element_name(el)) == want for el in table.offscreen)
    if len(hits) != 1 or hidden:
        return None
    n, el = hits[0]
    if el.get("role") in SECURE_ROLES or el.get("enabled") is False:
        return None
    if any(e.get("layer") for e in elements.values()) and not el.get("layer"):
        return None
    return n


def _scaled(v: int, k: float) -> int:
    """`v` times `k`, at least one 40 px line, same direction."""
    if not v:
        return 0
    return int(math.copysign(max(40, round(abs(v) * k)), v))


def plan(intent: Intent, width: int, height: int, pointer: tuple[int, int] | None = None) -> list[str]:
    """Command lines for `intent` on a frame of `width` x `height` pixels.

    `pointer` is the user's pointer in that frame's pixels, or None when it
    is unknown or outside the frame. Scrolls land at the pointer when known
    (the pointer then does not jump), else at the frame centre. A click
    needs the pointer.
    """
    if width <= 0 or height <= 0:
        raise InstantError("no screen frame yet")
    if pointer is not None and not (0 <= pointer[0] < width and 0 <= pointer[1] < height):
        pointer = None
    x, y = pointer if pointer is not None else (width // 2, height // 2)
    k = intent.kind
    if k == "scroll":
        dy = intent.dy
        if intent.pages:
            dy = int(math.copysign(max(NOTCH_PX, round(abs(intent.pages) * height * PAGE_FRACTION)), intent.pages))
        return [f"scroll {x} {y} {intent.dx} {dy}"]
    if k == "repeat":
        return [f"scroll {x} {y} {_scaled(intent.dx, intent.scale)} {_scaled(intent.dy, intent.scale)}"]
    if k == "press":
        # Emit "backspace" for canonical Backspace ("delete") so re-parsing on
        # Windows (where bare "delete" maps to forwarddelete) keeps VK_BACK.
        return ["press " + "+".join("backspace" if key == "delete" else key for key in intent.keys)]
    if k == "type":
        return ["type " + quote(intent.text)]
    if k == "open":
        if error := link_error(intent.text):
            raise InstantError(error)
        if len(intent.text) > MAX_LINK_CHARS:
            raise InstantError(f"open address exceeds {MAX_LINK_CHARS} characters")
        return ["open " + quote(intent.text)]
    if k == "click":
        if pointer is None:
            raise InstantError(
                "Point at what to click, then hold the talk keys and say “click”: "
                "the pointer is not over the screen Freefall sees."
            )
        if intent.count == 2:
            return [f"double {x} {y}"]
        return [f"click {x} {y}" + (" right" if intent.button == "right" else "")]
    raise InstantError(f"unknown instant command {k!r}")


def pointer_in_frame(gx: float, gy: float, frame, displays: dict) -> tuple[int, int] | None:
    """Global Quartz point -> pixels of `frame`, or None when outside it.

    A cropped frame (target-app capture) carries `region` [x, y, w, h] in
    global points; a whole-display frame maps through its display's origin
    and size from `session.create`.
    """
    if not (isinstance(gx, (int, float)) and isinstance(gy, (int, float)) and math.isfinite(gx) and math.isfinite(gy)):
        return None
    region = frame.meta.get("region")
    if isinstance(region, list) and len(region) == 4 and all(isinstance(v, (int, float)) for v in region):
        ox, oy, w_pt, h_pt = region
    else:
        d = displays.get(frame.meta.get("display"))
        if not d:
            return None
        try:
            ox, oy = float(d["origin"][0]), float(d["origin"][1])
            w_pt, h_pt = float(d["width_pt"]), float(d["height_pt"])
        except (KeyError, IndexError, TypeError, ValueError):
            return None
    if not (w_pt > 0 and h_pt > 0):
        return None
    lx, ly = gx - ox, gy - oy
    if not (0 <= lx < w_pt and 0 <= ly < h_pt):
        return None
    return int(lx * frame.width / w_pt), int(ly * frame.height / h_pt)
