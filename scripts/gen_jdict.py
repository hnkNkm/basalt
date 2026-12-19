#!/usr/bin/env python3
# Generate assets/jdict.bin: compact Japanese kana->kanji IME dictionary (JDIC v1).
#
# Source (preferred): mecab-ipadic CSV directory (EUC-JP), e.g.
#   git clone --depth 1 https://github.com/taku910/mecab /tmp/mecab
#   python3 scripts/gen_jdict.py /tmp/mecab/mecab-ipadic assets/jdict.bin
# or a .tar.gz of that tree:
#   python3 scripts/gen_jdict.py mecab.tar.gz assets/jdict.bin
# Curated fallback (no external source; ~416 entries):
#   python3 scripts/gen_jdict.py --fallback --out assets/jdict.bin
#
# Entries are ranked by ipadic word cost (lower = more common), preferring
# kanji surfaces over hiragana and dropping pure-katakana surfaces when a
# non-katakana candidate exists.  Verbs/adjectives keep only base forms.
# A small hand-curated override table (CURATED below) fixes the ordering of
# common words and supplies entries missing from ipadic (e.g. こんにちは ->
# 今日は).  If no source is given, the script emits the curated table alone.
#
# Binary layout (little-endian):
#   header 16 bytes:
#     0..4   magic "JDIC"
#     4..6   u16 version = 1
#     6..8   u16 reserved = 0
#     8..12  u32 entry_count
#     12..16 u32 index_off = 16
#   index (entry_count * 12 bytes at index_off):
#     u32 reading_off, u32 data_off, u16 reading_len, u16 cand_count
#     sorted strictly ascending by UTF-8 reading bytes
#   blob (starts 4-byte aligned after index):
#     all reading bytes and candidate blocks; a candidate block is
#     cand_count * (u8 byte_len + UTF-8 bytes)
#
# Stdlib only; deterministic.

import csv
import glob
import io
import struct
import sys
import tarfile
from pathlib import Path

MAGIC = b"JDIC"
VERSION = 1
HEADER_SIZE = 16
INDEX_ENTRY_SIZE = 12
MAX_BYTES = 49152          # hard asset budget (48 KiB)
ENTRY_TARGET = 1500        # target number of readings
BASELINE_BUDGET = 46500    # keep room for extra candidates
MAX_CANDIDATES = 16

# Curated overrides: reading -> ordered candidate list.  These words are
# always present and their order wins over ipadic costs.  Extra ipadic
# candidates are appended after these (within the size budget).
CURATED = {
    # --- required / greeting basics ---
    "にほんご": ["日本語"],
    "かんじ": ["漢字", "感じ", "幹事", "監事", "換字"],
    "がっこう": ["学校", "學校"],
    "しゃいん": ["社員", "社印"],
    "にほん": ["日本", "二本"],
    "きょう": ["今日", "京", "強", "教"],
    "てんき": ["天気", "転機", "転記"],
    "ひと": ["人", "ひと", "他人"],
    "ほん": ["本", "ほん", "翻"],
    "ありがとう": ["有難う", "ありがとう", "有り難う"],
    "こんにちは": ["今日は", "こんにちは"],
    "たべる": ["食べる", "たべる"],
    "のむ": ["飲む", "呑む", "のむ"],
    "かく": ["書く", "描く", "掻く", "かく", "核", "各"],
    "よむ": ["読む", "詠む", "よむ"],
    "みる": ["見る", "診る", "看る", "みる"],
    "いく": ["行く", "いく", "逝く", "育"],
    "いう": ["言う", "云う", "いう"],
    "はなし": ["話", "話し", "噺", "はなし"],
    "じかん": ["時間", "次官", "じかん"],
    "でんわ": ["電話", "でんわ"],
    "せんせい": ["先生", "先制", "宣誓"],
    "ともだち": ["友達", "友だち", "ともだち"],
    "おおきい": ["大きい", "おおきい"],
    "ちいさい": ["小さい", "ちいさい"],
    "あたらしい": ["新しい", "あたらしい"],
    "ふぁいる": ["ファイル"],
    # --- greetings / pronouns ---
    "おはよう": ["おはよう", "お早う"],
    "こんばんは": ["今晩は", "こんばんは"],
    "さようなら": ["さようなら", "左様なら"],
    "すみません": ["すみません", "済みません"],
    "ごめんなさい": ["ごめんなさい", "御免なさい"],
    "おやすみなさい": ["おやすみなさい", "お休みなさい"],
    "いただきます": ["いただきます", "頂きます"],
    "おねがいします": ["お願いします"],
    "わたし": ["私", "わたし"],
    "あなた": ["貴方", "あなた"],
    "かれ": ["彼", "かれ"],
    "かのじょ": ["彼女", "かのじょ"],
    "だれ": ["誰", "だれ"],
    "なに": ["何", "なに"],
    "なん": ["何", "なん"],
    "これ": ["これ", "此れ"],
    "それ": ["それ", "其れ"],
    "あれ": ["あれ", "彼れ"],
    "ここ": ["ここ", "此処"],
    "そこ": ["そこ", "其処"],
    "あそこ": ["あそこ", "彼処"],
    "どこ": ["何処", "どこ"],
    "いつ": ["何時", "いつ"],
    "なぜ": ["何故", "なぜ"],
    "どう": ["どう", "如何"],
    "どれ": ["何れ", "どれ"],
    "こちら": ["こちら", "此方"],
    "そちら": ["そちら", "其方"],
    "あちら": ["あちら", "彼方"],
    # --- time ---
    "あさ": ["朝", "あさ"],
    "ひる": ["昼", "ひる"],
    "よる": ["夜", "よる"],
    "ゆうがた": ["夕方"],
    "けさ": ["今朝"],
    "こんや": ["今夜"],
    "あした": ["明日", "あした"],
    "あす": ["明日", "あす"],
    "きのう": ["昨日", "きのう"],
    "まいにち": ["毎日"],
    "いま": ["今", "いま"],
    "とき": ["時", "とき"],
    "ふん": ["分", "ふん"],
    "びょう": ["秒"],
    "ひ": ["日", "火", "比", "非"],
    "つき": ["月", "付き", "つき"],
    "とし": ["年", "とし"],
    "しゅう": ["週", "州"],
    # --- school / language / work ---
    "だいがく": ["大学"],
    "こうこう": ["高校", "航行", "孝行"],
    "ちゅうがく": ["中学"],
    "がくせい": ["学生", "学制", "楽聖"],
    "せいと": ["生徒", "制度"],
    "きょうしつ": ["教室"],
    "べんきょう": ["勉強"],
    "しゅくだい": ["宿題"],
    "しけん": ["試験", "私見"],
    "しつもん": ["質問"],
    "もんだい": ["問題"],
    "こたえ": ["答え", "応え"],
    "いみ": ["意味"],
    "ことば": ["言葉", "詞"],
    "ぶんしょう": ["文章"],
    "もじ": ["文字"],
    "えいご": ["英語"],
    "としょかん": ["図書館"],
    "かいしゃ": ["会社", "会釈"],
    "しごと": ["仕事"],
    "かいぎ": ["会議"],
    "じむしょ": ["事務所"],
    "ぶちょう": ["部長"],
    "しゃちょう": ["社長"],
    "なまえ": ["名前"],
    "じゅうしょ": ["住所"],
    # --- home / family / people ---
    "いえ": ["家", "いえ"],
    "へや": ["部屋"],
    "だいどころ": ["台所"],
    "ふろ": ["風呂", "風炉"],
    "にわ": ["庭"],
    "かぞく": ["家族"],
    "ちち": ["父", "乳"],
    "はは": ["母"],
    "あに": ["兄"],
    "あね": ["姉"],
    "おとうと": ["弟"],
    "いもうと": ["妹"],
    "おとな": ["大人"],
    "おとこ": ["男"],
    "おんな": ["女"],
    "こども": ["子供", "子ども"],
    "かお": ["顔"],
    "こ": ["子", "児", "個", "故"],
    "て": ["手"],
    "あし": ["足", "脚"],
    "め": ["目", "芽"],
    "みみ": ["耳"],
    "くち": ["口"],
    "あたま": ["頭"],
    "からだ": ["体", "身体"],
    # --- places / nature / things ---
    "がいこく": ["外国"],
    "せかい": ["世界"],
    "くに": ["国", "邦"],
    "まち": ["町", "街"],
    "むら": ["村"],
    "えき": ["駅", "益", "液"],
    "でんしゃ": ["電車"],
    "くるま": ["車", "くるま"],
    "じてんしゃ": ["自転車"],
    "ひこうき": ["飛行機"],
    "みち": ["道", "未知"],
    "みせ": ["店", "見せ"],
    "あめ": ["雨", "飴"],
    "ゆき": ["雪", "行き", "ゆき"],
    "かぜ": ["風", "風邪"],
    "そら": ["空", "そら"],
    "うみ": ["海", "膿"],
    "やま": ["山", "やま"],
    "かわ": ["川", "河", "側"],
    "はな": ["花", "鼻", "華"],
    "き": ["木", "気", "機", "期", "生", "来"],
    "みず": ["水"],
    "かね": ["金", "鐘"],
    "おかね": ["お金"],
    # --- food / shopping ---
    "かいもの": ["買い物"],
    "りょうり": ["料理", "両利き"],
    "たべもの": ["食べ物"],
    "のみもの": ["飲み物"],
    "おちゃ": ["お茶"],
    "ごはん": ["ご飯", "御飯"],
    "あさごはん": ["朝ごはん", "朝御飯"],
    "ひるごはん": ["昼ごはん", "昼御飯"],
    "ばんごはん": ["晩ごはん", "晩御飯"],
    "にく": ["肉"],
    "さかな": ["魚", "肴"],
    "やさい": ["野菜"],
    "くだもの": ["果物"],
    "たまご": ["卵", "玉子"],
    "ぎゅうにゅう": ["牛乳"],
    "ぱん": ["パン"],
    "こーひー": ["コーヒー"],
    "のみます": ["飲みます"],
    # --- health / body ---
    "びょうき": ["病気"],
    "びょういん": ["病院"],
    "くすり": ["薬", "くすり"],
    "げんき": ["元気"],
    "たいちょう": ["体調"],
    # --- adjectives ---
    "ふるい": ["古い", "ふるい"],
    "よい": ["良い", "よい", "善い", "好い"],
    "いい": ["良い", "いい"],
    "わるい": ["悪い", "わるい"],
    "たかい": ["高い", "高い"],
    "やすい": ["安い", "やすい"],
    "おおい": ["多い", "大井"],
    "すくない": ["少ない"],
    "はやい": ["早い", "速い", "はやい"],
    "おそい": ["遅い", "おそい"],
    "おもしろい": ["面白い", "おもしろい"],
    "たのしい": ["楽しい", "たのしい"],
    "うれしい": ["嬉しい", "うれしい"],
    "かなしい": ["悲しい", "かなしい"],
    "むずかしい": ["難しい", "むずかしい"],
    "やさしい": ["易しい", "優しい", "やさしい"],
    "かわいい": ["可愛い", "かわいい"],
    "きれい": ["綺麗", "きれい", "奇麗"],
    "ゆうめい": ["有名"],
    "たいせつ": ["大切"],
    "かんたん": ["簡単", "簡短"],
    "べんり": ["便利"],
    "しずか": ["静か", "静"],
    "すき": ["好き", "隙", "すき"],
    "きらい": ["嫌い", "きらい"],
    "じょうず": ["上手"],
    "へた": ["下手", "へた"],
    "ながい": ["長い", "ながい"],
    "みじかい": ["短い"],
    "おもい": ["重い", "思い"],
    "かるい": ["軽い"],
    "あつい": ["暑い", "熱い", "厚い", "篤い"],
    "さむい": ["寒い"],
    "あたたかい": ["暖かい", "温かい"],
    "すずしい": ["涼しい"],
    "ひろい": ["広い"],
    "せまい": ["狭い"],
    "あかるい": ["明るい"],
    "くらい": ["暗い", "位", "くらい"],
    # --- verbs ---
    "する": ["する", "為る"],
    "いる": ["いる", "居る", "要る", "入る"],
    "ある": ["ある", "有る", "在る"],
    "なる": ["なる", "成る", "鳴る"],
    "できる": ["出来る", "できる"],
    "くる": ["来る", "くる"],
    "かえる": ["帰る", "変える", "買える", "返る"],
    "きく": ["聞く", "聴く", "効く", "利く"],
    "はなす": ["話す", "放す", "離す"],
    "かう": ["買う", "飼う"],
    "うる": ["売る", "得る"],
    "まつ": ["待つ"],
    "あう": ["会う", "合う", "遭う"],
    "おもう": ["思う"],
    "しる": ["知る", "汁"],
    "わかる": ["分かる", "解る", "判る"],
    "つかう": ["使う", "遣う"],
    "つくる": ["作る", "造る", "創る"],
    "とる": ["取る", "撮る", "採る", "盗る"],
    "もつ": ["持つ"],
    "たつ": ["立つ", "経つ", "発つ", "建つ"],
    "すわる": ["座る", "坐る"],
    "あるく": ["歩く"],
    "はしる": ["走る"],
    "とぶ": ["飛ぶ", "跳ぶ"],
    "あそぶ": ["遊ぶ"],
    "まなぶ": ["学ぶ"],
    "おしえる": ["教える"],
    "ならう": ["習う", "倣う"],
    "おぼえる": ["覚える"],
    "わすれる": ["忘れる"],
    "はいる": ["入る", "這入る"],
    "でる": ["出る", "出る"],
    "あける": ["開ける", "明ける", "空ける"],
    "しめる": ["閉める", "締める", "占める", "湿る"],
    "はじめる": ["始める", "初める"],
    "おわる": ["終わる", "終る"],
    "いきる": ["生きる"],
    "しぬ": ["死ぬ"],
    "ねる": ["寝る", "練る", "錬る"],
    "おきる": ["起きる"],
    "きる": ["着る", "切る"],
    "はく": ["履く", "吐く", "掃く"],
    "あらう": ["洗う"],
    "うたう": ["歌う", "唄う", "謡う"],
    "わらう": ["笑う"],
    "なく": ["泣く", "鳴く", "無く"],
    "おこる": ["怒る", "起こる"],
    "よろこぶ": ["喜ぶ"],
    "たすける": ["助ける", "扶ける"],
    "てつだう": ["手伝う"],
    "がんばる": ["頑張る", "がんばる"],
    "はたらく": ["働く"],
    "やすむ": ["休む"],
    "およぐ": ["泳ぐ"],
    "のる": ["乗る", "載る"],
    "おりる": ["降りる", "下りる"],
    "わたる": ["渡る", "亘る"],
    "わたす": ["渡す"],
    "かえす": ["返す", "帰す"],
    "かんがえる": ["考える", "考れる"],
    "おもいだす": ["思い出す"],
    "つかれる": ["疲れる"],
    "つづける": ["続ける"],
    # --- everyday nouns ---
    "ねこ": ["猫"],
    "いぬ": ["犬", "戌"],
    "おいしい": ["美味しい", "おいしい"],
    "すし": ["寿司", "鮨"],
    "りんご": ["林檎", "りんご"],
    "みかん": ["蜜柑", "みかん"],
    "ばなな": ["バナナ"],
    "おにぎり": ["お握り", "おにぎり"],
    "べんとう": ["弁当"],
    "みそしる": ["味噌汁"],
    "てんぷら": ["天ぷら"],
    "らーめん": ["ラーメン"],
    "おかあさん": ["お母さん"],
    "おとうさん": ["お父さん"],
    "おにいさん": ["お兄さん"],
    "おねえさん": ["お姉さん"],
    "おばあさん": ["お婆さん"],
    "おじいさん": ["お爺さん"],
    "きょうだい": ["兄弟"],
    "しんぶん": ["新聞"],
    "ざっし": ["雑誌"],
    "てがみ": ["手紙"],
    "はがき": ["葉書", "はがき"],
    "きっぷ": ["切符"],
    "さいふ": ["財布"],
    "かさ": ["傘", "嵩"],
    "かぎ": ["鍵", "鍵"],
    "とけい": ["時計"],
    "めがね": ["眼鏡", "めがね"],
    "ふく": ["服", "福"],
    "くつ": ["靴", "くつ"],
    "ぼうし": ["帽子"],
    "しろ": ["白", "城"],
    "くろ": ["黒"],
    "あか": ["赤", "垢"],
    "あお": ["青"],
    "みどり": ["緑"],
    "きいろ": ["黄色"],
    "いろ": ["色"],
    "おと": ["音", "弟"],
    "こえ": ["声"],
    "かたち": ["形", "容"],
    "ほし": ["星", "干し"],
    "たいよう": ["太陽"],
    "みんな": ["皆", "みんな"],
    "そうじ": ["掃除"],
    "せんたく": ["洗濯"],
    "りょうしん": ["両親"],
    "そと": ["外"],
    "なか": ["中", "仲"],
    "まえ": ["前"],
    "あと": ["後", "跡"],
    "うえ": ["上", "植え"],
    "した": ["下", "舌"],
    "みぎ": ["右"],
    "ひだり": ["左"],
    "ちかく": ["近く"],
    "となり": ["隣"],
    "あいだ": ["間", "あいだ"],
    "うしろ": ["後ろ"],
    "よこ": ["横"],
    "はし": ["橋", "箸", "端"],
    "かみ": ["神", "紙", "髪", "上"],
    "もり": ["森"],
    "はやし": ["林"],
    "いけ": ["池"],
    "しま": ["島", "縞"],
    "くうこう": ["空港"],
    "こうえん": ["公園", "講演"],
    "ぎんこう": ["銀行"],
    "ゆうびんきょく": ["郵便局"],
    "ぱそこん": ["パソコン"],
    "でぱーと": ["デパート"],
    "えれべーたー": ["エレベーター"],
    "きしゃ": ["汽車", "記者", "貴社"],
    "ひしょ": ["秘書"],
    "うんてん": ["運転"],
    "うんてんしゅ": ["運転手"],
    "けいかん": ["警官"],
    "いしゃ": ["医者", "慰謝"],
    "かんごし": ["看護師"],
    "かれし": ["彼氏"],
    "こいびと": ["恋人"],
    "えいが": ["映画"],
    "おんがく": ["音楽"],
    "うた": ["歌", "唄"],
    "しゃしん": ["写真"],
    "え": ["絵", "柄"],
    "ほんや": ["本屋"],
    "たいいく": ["体育"],
    "りか": ["理科", "李下"],
    "さんすう": ["算数"],
    "こくご": ["国語"],
    "すうがく": ["数学"],
    "れきし": ["歴史"],
    "ちり": ["地理", "塵"],
    "ぶんか": ["文化"],
    "しゃかい": ["社会"],
    "かがく": ["科学", "化学"],
    "きかい": ["機械", "機会"],
    "でんき": ["電気", "伝記"],
    "すいどう": ["水道"],
    "てつどう": ["鉄道"],
    "みなと": ["港", "湊"],
    "ふね": ["船", "舟"],
    "たばこ": ["煙草", "たばこ"],
    "さけ": ["酒", "鮭"],
    "びーる": ["ビール"],
    "こめ": ["米"],
    "むぎ": ["麦"],
    "しお": ["塩", "潮"],
    "さとう": ["砂糖"],
    "しょうゆ": ["醤油"],
    "みそ": ["味噌"],
    "あぶら": ["油", "脂"],
    "ちゃ": ["茶"],
    "くさ": ["草"],
    "くも": ["雲", "蜘蛛"],
    "かみなり": ["雷"],
    # --- adverbs / other common ---
    "とても": ["とても", "迚も"],
    "すこし": ["少し", "すこし"],
    "たくさん": ["沢山", "たくさん"],
    "ぜんぶ": ["全部"],
    "いっしょ": ["一緒"],
    "だいじょうぶ": ["大丈夫"],
    "たぶん": ["多分"],
    "きっと": ["きっと", "屹度"],
    "すぐ": ["直ぐ", "すぐ"],
    "もう": ["もう", "已う"],
    "まだ": ["まだ", "未だ"],
    "ゆっくり": ["ゆっくり"],
    "はっきり": ["はっきり"],
    "そして": ["そして", "然して"],
    "しかし": ["しかし", "然し"],
    "だから": ["だから", "だから"],
    "でも": ["でも"],
    "また": ["又", "また", "股"],
    "たしか": ["確か"],
    "ほんとう": ["本当", "ほんとう"],
    "ほんとに": ["本当に"],
    "ありがたい": ["有難い", "ありがたい"],
}

def hiragana_reading(s):
    """Convert katakana reading to hiragana; return None if unsupported."""
    out = []
    for ch in s:
        o = ord(ch)
        if 0x30A1 <= o <= 0x30F6:
            out.append(chr(o - 0x60))
        elif 0x3041 <= o <= 0x3096 or o == 0x30FC:
            out.append(ch)
        else:
            return None
    return "".join(out)


def valid_reading(rd):
    if not rd or len(rd) > 8 or len(rd.encode("utf-8")) > 48:
        return False
    for ch in rd:
        o = ord(ch)
        if not (0x3041 <= o <= 0x3096 or o == 0x30FC):
            return False
    return True


def valid_surface(s):
    if not s or len(s.encode("utf-8")) > 120:
        return False
    for ch in s:
        o = ord(ch)
        if o < 0x20 or o == 0x7F or ch.isspace():
            return False
        if not (
            0x3041 <= o <= 0x3096
            or 0x30A1 <= o <= 0x30F6
            or o == 0x30FC
            or 0x4E00 <= o <= 0x9FFF
            or 0x3400 <= o <= 0x4DBF
            or o == 0x3005
        ):
            return False
    return True


def is_kanji(ch):
    o = ord(ch)
    return 0x4E00 <= o <= 0x9FFF or 0x3400 <= o <= 0x4DBF or o == 0x3005


def is_katakana_surface(s):
    return all(0x30A1 <= ord(ch) <= 0x30F6 or ord(ch) == 0x30FC for ch in s)


def surface_class(s):
    if any(is_kanji(ch) for ch in s):
        return 0
    if is_katakana_surface(s):
        return 2
    return 1


def iter_source_rows(source):
    """Yield (surface, pos1, pos2, cform, reading, cost) from ipadic source."""
    path = Path(source)
    if path.is_dir():
        names = sorted(glob.glob(str(path / "*.csv")))
        if not names:
            raise SystemExit(f"no *.csv files in {path}")
        for name in names:
            data = open(name, "rb").read().decode("euc_jp")
            for row in csv.reader(io.StringIO(data)):
                if len(row) < 13:
                    continue
                yield row[0], row[4], row[5], row[9], row[11], int(row[3])
    elif path.is_file():
        with tarfile.open(path, "r:*") as tf:
            members = sorted(
                (m for m in tf.getmembers()
                 if m.isfile() and m.name.endswith(".csv") and "/mecab-ipadic/" in m.name),
                key=lambda m: m.name,
            )
            if not members:
                raise SystemExit(f"no mecab-ipadic *.csv members in {path}")
            for m in members:
                raw = tf.extractfile(m).read()
                data = raw.decode("euc_jp")
                for row in csv.reader(io.StringIO(data)):
                    if len(row) < 13:
                        continue
                    yield row[0], row[4], row[5], row[9], row[11], int(row[3])
    else:
        raise SystemExit(f"source not found: {source}")


def candidates_for(rd, pool):
    """Merge curated candidates (first) with ipadic candidates (deduped)."""
    out = []
    seen = set()
    for s in CURATED.get(rd, ()):
        if valid_surface(s) and s not in seen:
            out.append(s)
            seen.add(s)
    for s in (pool.get(rd, ()) if pool else ()):
        if len(out) >= MAX_CANDIDATES:
            break
        if s not in seen:
            out.append(s)
            seen.add(s)
    return out[:MAX_CANDIDATES]


def encoded_cost(rd, cand):
    return len(rd.encode("utf-8")) + 1 + len(cand.encode("utf-8"))


def load_all(source):
    """Return reading -> ordered surfaces and effective cost per reading."""
    best = {}
    for surf, pos1, pos2, cform, reading, cost in iter_source_rows(source):
        if not valid_surface(surf):
            continue
        if pos1 == "名詞":
            if pos2 in ("非自立", "代名詞"):
                continue
        elif pos1 in ("動詞", "形容詞"):
            if cform != "基本形":
                continue
        elif pos1 in ("副詞", "連体詞", "接続詞", "感動詞", "接頭詞"):
            pass
        else:
            continue
        rd = hiragana_reading(reading)
        if not valid_reading(rd):
            continue
        d = best.setdefault(rd, {})
        old = d.get(surf)
        if old is None or cost < old:
            d[surf] = cost

    pool = {}
    best_cost = {}
    class_penalty = (0, 500, 3000)
    for rd, surfaces in best.items():
        nonkat = {s: c for s, c in surfaces.items() if not is_katakana_surface(s)}
        chosen = nonkat if nonkat else surfaces
        items = sorted(chosen.items(), key=lambda kv: (surface_class(kv[0]), kv[1], kv[0]))
        pool[rd] = [s for s, _ in items]
        s0, c0 = items[0]
        best_cost[rd] = c0 + class_penalty[surface_class(s0)]
    return pool, best_cost


def make_asset(pool, best_cost):
    curated_readings = [rd for rd in CURATED if valid_reading(rd)]
    entries = {}
    for rd in curated_readings:
        c = candidates_for(rd, pool)
        if c:
            entries[rd] = c

    fill_order = []
    if pool:
        for rd in pool:
            if rd in entries or len(rd) > 3:
                continue
            base = best_cost.get(rd, 10**9)
            score = base + 1000 * (len(rd) - 1)
            fill_order.append((score, base, rd))
        fill_order.sort()

    base_size = HEADER_SIZE + INDEX_ENTRY_SIZE * len(entries)
    for rd, cands in entries.items():
        base_size += encoded_cost(rd, cands[0])

    # Add fill entries up to ENTRY_TARGET while keeping room for extras.
    for score, base, rd in fill_order:
        if len(entries) >= ENTRY_TARGET:
            break
        c = candidates_for(rd, pool)
        if not c:
            continue
        add = INDEX_ENTRY_SIZE + encoded_cost(rd, c[0])
        if base_size + add > BASELINE_BUDGET:
            continue
        entries[rd] = c
        base_size += add

    # Allocate extra candidates round-robin by priority (curated first,
    # then fill in score order), up to the hard byte budget.
    ordered_priority = []
    seen = set()
    for rd in curated_readings:
        if rd in entries and rd not in seen:
            seen.add(rd)
            ordered_priority.append(rd)
    for _, _, rd in fill_order:
        if rd in entries and rd not in seen:
            seen.add(rd)
            ordered_priority.append(rd)

    extra_counts = {rd: 1 for rd in entries}
    current_size = base_size
    for _depth in range(1, 6):  # candidate index 1..5 (2nd..6th)
        for rd in ordered_priority:
            cands = entries[rd]
            if len(cands) <= extra_counts[rd]:
                continue
            cand = cands[extra_counts[rd]]
            add = 1 + len(cand.encode("utf-8"))
            if current_size + add > MAX_BYTES:
                continue
            extra_counts[rd] += 1
            current_size += add

    selected = {rd: entries[rd][:extra_counts[rd]] for rd in entries}
    return selected


def serialize(selected):
    ordered = sorted(selected, key=lambda r: r.encode("utf-8"))
    count = len(ordered)
    index_off = HEADER_SIZE
    blob_start = HEADER_SIZE + INDEX_ENTRY_SIZE * count
    blob_start = (blob_start + 3) & ~3
    blob = bytearray()
    index_entries = []
    for rd in ordered:
        rbytes = rd.encode("utf-8")
        cands = selected[rd]
        r_off = blob_start + len(blob)
        blob += rbytes
        d_off = blob_start + len(blob)
        for c in cands:
            cb = c.encode("utf-8")
            assert 1 <= len(cb) <= 120
            blob.append(len(cb))
            blob += cb
        index_entries.append((r_off, d_off, len(rbytes), len(cands)))

    out = bytearray()
    out += struct.pack("<4sHHII", MAGIC, VERSION, 0, count, index_off)
    for r_off, d_off, r_len, c_count in index_entries:
        out += struct.pack("<IIHH", r_off, d_off, r_len, c_count)
    assert blob_start - len(out) < 4
    out += b"\x00" * (blob_start - len(out))
    out += blob
    return bytes(out)


def main(argv):
    args = argv[1:]
    source = None
    out_path = "assets/jdict.bin"
    fallback = False
    positional = []
    i = 0
    while i < len(args):
        a = args[i]
        if a in ("-h", "--help"):
            print("usage: gen_jdict.py [--source DIR|TAR.GZ] [--out OUT.bin] [--fallback] [SOURCE [OUT]]")
            return
        if a == "--source" and i + 1 < len(args):
            source = args[i + 1]
            i += 2
        elif a == "--out" and i + 1 < len(args):
            out_path = args[i + 1]
            i += 2
        elif a == "--fallback":
            fallback = True
            i += 1
        else:
            positional.append(a)
            i += 1
    if len(positional) > 2:
        raise SystemExit("usage: gen_jdict.py [--source DIR|TAR.GZ] [--out OUT.bin] [--fallback] [SOURCE [OUT]]")
    if positional:
        source = positional[0]
    if len(positional) == 2:
        out_path = positional[1]
    if fallback:
        source = None

    if source:
        pool, best_cost = load_all(source)
        source_desc = source
    else:
        pool, best_cost = {}, {}
        source_desc = "builtin curated fallback (no ipadic source given)"

    selected = make_asset(pool, best_cost)
    data = serialize(selected)
    if len(data) > MAX_BYTES:
        raise SystemExit(f"asset too large: {len(data)} > {MAX_BYTES}")

    out = Path(out_path)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_bytes(data)

    ncands = sum(len(v) for v in selected.values())
    print(f"source: {source_desc}")
    print(f"wrote:  {out} ({len(data)} bytes, {len(selected)} entries, {ncands} candidates)")
    import hashlib
    print(f"sha256: {hashlib.sha256(data).hexdigest()}")
    for rd in ("にほんご", "かんじ", "がっこう", "しゃいん", "こんにちは", "ありがとう"):
        print(f"  {rd}: {' / '.join(selected.get(rd, ['<missing>']))}")


if __name__ == "__main__":
    main(sys.argv)
