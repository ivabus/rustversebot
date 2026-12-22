#import "prelude.typ": conf, season_dates, affinities

#let album = sys.inputs.at("album", default: "false") == "true"
#show: conf.with(mode: "da", size: "small", numbered: album)

#let input = json("input.json");

#let header = align(center)[
  #image("images/da.webp", width: 33%)
  #input.name, id: #input.id\
  #season_dates(input)
]

// Reserve one page for the buffs and up to four for Shiyu in a ten-photo album.
#let count = input.modes.map(mode => mode.zone.len()).sum()
#let per-page = calc.max(1, calc.ceil(count / 5))
#let index = 0
#let buffs = (:)
#for mode in input.modes {
  for room in mode.zone.values() {
    for (key, buff) in room.selectable_buff.pairs() {
      if key not in buffs { buffs.insert(key, buff) }
    }
  }
}

#header
#if buffs.len() > 0 {
  rect(width: 100%, radius: 10pt)[
    #for (idx, (id, buff)) in buffs.pairs().enumerate() [

      #text(size: 11pt)[#buff.title]

      #set text(size: 8pt)
      #buff.desc
      #v(0.1cm)

      #if idx + 1 < buffs.len() [
        #line(length: 100%, stroke: white)
      ]
    ]
  ]
  if album {
    pagebreak()
    header
  }
}

#for mode in input.modes {
  let zones = mode.zone.pairs().sorted(key: pair => (
    pair.last().at("stage_num", default: 0), pair.first().len(), pair.first(),
  ))
  for (id, room) in zones {
    if album and index > 0 and calc.rem(index, per-page) == 0 {
      pagebreak()
      header
    }
    index += 1
    rect(stroke: if mode.zone_type == 1002 { red } else { white }, width: 100%, radius: 10pt)[
      #set text(size: 8pt)
      #let rooms_list = room.layer_room.values()
      #let monsters = if rooms_list.len() > 0 { rooms_list.first().monster_list.values() } else { () }
      // Some previews start with an unnamed placeholder for the boss.
      #let boss = monsters.find(m => m.at("name", default: "") != "")
      #if boss == none and monsters.len() > 0 { boss = monsters.first() }
      #text(size: 11pt, baseline: 2pt)[#room.name.replace("_", "_\u{200b}")]

      #if boss != none [
        #affinities(boss.element, stacked: false)

        #let stats = boss.stats
        HP: #int(calc.round(stats.at("hp"))) #h(0.5cm) ATK: #int(calc.round(stats.at("attack"))) #h(0.5cm) DEF: #int(calc.round(stats.at("defence")))
      ]

      #for buff in room.layer_buff.values().filter(x => x.desc.len() != 0) [
        #let lines = buff.desc.replace("\n", "").replace("·", "\n·").trim()
        #lines\
      ]
    ]
  }
}
