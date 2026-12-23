# frozen_string_literal: true

# ruby dev/test/dsstore_test.rb

require "minitest/autorun"
require_relative "../dsstore"
require "rexml/document"

# Reads a .DS_Store back the way Finder does: header, block table, table
# of contents, free lists, then the tree's one leaf page. Independent of
# the writer on purpose; it checks what the bytes say, not what was meant.
class Reader
  attr_reader :root_offset, :blocks, :toc, :free, :records, :superblock

  def initialize(bytes)
    @bytes = bytes
    magic, tag, @root_offset, root_size, again = bytes.unpack("Na4NNN")
    raise "not a .DS_Store: #{magic} #{tag}" unless magic == 1 && tag == "Bud1" && again == @root_offset

    root = block(@root_offset, root_size)
    count, = root.unpack("N")
    @blocks = root[8, count * 4].unpack("N*").map { |e| [e & ~0x1f, 1 << (e & 0x1f)] }
    pos = 8 + ((count + 255) / 256) * 1024
    toc_count = root[pos, 4].unpack1("N")
    pos += 4
    @toc = {}
    toc_count.times do
      len = root[pos].ord
      @toc[root[pos + 1, len]] = root[pos + 1 + len, 4].unpack1("N")
      pos += 5 + len
    end
    @free = (0...32).map do |width|
      n = root[pos, 4].unpack1("N")
      list = root[pos + 4, n * 4].unpack("N*")
      pos += 4 + n * 4
      list.map { |addr| [addr, 1 << width] }
    end
    @superblock = block(*@blocks[@toc.fetch("DSDB")])[0, 20].unpack("N5")
    @records = leaf(@superblock[0])
  end

  # Block addresses count from 4 bytes into the file.
  def block(addr, size)
    @bytes[addr + 4, size]
  end

  def leaf(id)
    page = block(*@blocks[id])
    kind, count = page.unpack("NN")
    raise "node #{id} is not a leaf" unless kind.zero?

    pos = 8
    Array.new(count) do
      len = page[pos, 4].unpack1("N")
      name = page[pos + 4, len * 2].force_encoding("UTF-16BE").encode("UTF-8")
      pos += 4 + len * 2
      code, type = page[pos, 8].unpack("a4a4")
      pos += 8
      value =
        case type
        when "blob"
          size = page[pos, 4].unpack1("N")
          pos += 4 + size
          page[pos - size, size]
        when "long"
          pos += 4
          page[pos - 4, 4].unpack1("N")
        else raise "unexpected record type #{type}"
        end
      [name, code, value]
    end
  end
end

# A binary plist as a hash, through plutil's XML form: JSON has no place
# for the alias bytes.
def plist(bytes)
  command = RUBY_PLATFORM.include?("linux") ? %w[plistutil -f xml] : %w[plutil -convert xml1 -o - -]
  xml = IO.popen(command, "r+") do |io|
    io.write(bytes)
    io.close_write
    io.read
  end
  dict = REXML::Document.new(xml).root.elements["dict"]
  dict.elements.to_a.each_slice(2).to_h do |key, value|
    [key.text, case value.name
               when "true" then true
               when "false" then false
               when "integer" then Integer(value.text)
               when "real" then Float(value.text)
               when "data" then value.text.unpack1("m")
               else value.text
               end]
  end
end

class DSStoreTest < Minitest::Test
  LAYOUT = DSStore::Layout.new(
    volume_name: "inboxctl",
    background: "/.background/background.tiff",
    window: [200, 120, 768, 512],
    icon_size: 128,
    text_size: 12,
    icons: { "inboxctl.app" => [200, 246], "Applications" => [568, 246] },
  ).freeze

  def setup
    @reader = Reader.new(DSStore.render(LAYOUT))
  end

  def test_the_header_names_the_block_table
    assert_equal @reader.root_offset, @reader.blocks[0][0]
  end

  def test_blocks_and_free_space_tile_without_overlap
    used = @reader.blocks + [[0, 32]]
    all = (used + @reader.free.flatten(1)).sort
    all.each { |addr, size| assert_equal 0, addr % size, "block at #{addr} is not aligned to #{size}" }
    all.each_cons(2) { |(a, sa), (b, _)| assert_operator a + sa, :<=, b, "blocks at #{a} and #{b} overlap" }
    assert_equal 1 << 31, all.sum { |_, size| size }, "blocks and free lists do not add up to the whole space"
  end

  def test_the_tree_is_one_leaf_holding_every_record
    _, levels, count, nodes, = @reader.superblock
    assert_equal 0, levels
    assert_equal 1, nodes
    assert_equal count, @reader.records.size
  end

  def test_records_are_ordered_by_name_then_code
    keys = @reader.records.map { |name, code, _| [name.downcase, code] }
    assert_equal keys.sort, keys
  end

  def test_each_icon_gets_its_position
    LAYOUT.icons.each do |name, (x, y)|
      record = @reader.records.find { |n, code, _| n == name && code == "Iloc" }
      refute_nil record, "no Iloc for #{name}"
      assert_equal [x, y], record[2].unpack("NN")
    end
  end

  def test_the_window_record_carries_the_bounds_and_hides_the_chrome
    window = plist(folder_record("bwsp"))
    assert_equal "{{200, 120}, {768, 512}}", window["WindowBounds"]
    refute window["ShowToolbar"]
    refute window["ShowSidebar"]
    refute window["ShowStatusBar"]
  end

  def test_the_view_record_names_the_picture_and_the_icon_size
    view = plist(folder_record("icvp"))
    assert_equal 2, view["backgroundType"]
    assert_equal 128, view["iconSize"]
    assert_equal 12, view["textSize"]
    assert_equal "none", view["arrangeBy"]
    alias_bytes = view["backgroundImageAlias"]
    assert_equal DSStore::Alias.new(volume_name: "inboxctl", path: "/.background/background.tiff").to_s, alias_bytes
  end

  def test_the_alias_records_its_own_length_and_the_paths_finder_resolves_by
    bytes = DSStore::Alias.new(volume_name: "inboxctl", path: "/.background/background.tiff").to_s
    _, length, version = bytes.unpack("a4nn")
    assert_equal bytes.bytesize, length
    assert_equal 2, version
    tags = alias_tags(bytes)
    assert_equal "inboxctl", tags[15].force_encoding("UTF-16BE").encode("UTF-8")
    assert_equal "background.tiff", tags[14].force_encoding("UTF-16BE").encode("UTF-8")
    assert_equal "/.background/background.tiff", tags[18]
    assert_equal "/Volumes/inboxctl", tags[19]
    assert_equal "inboxctl:.background:background.tiff", tags[2]
  end

  def test_the_alias_refuses_a_path_not_rooted_at_the_volume
    assert_raises(ArgumentError) { DSStore::Alias.new(volume_name: "inboxctl", path: "bg.png") }
  end

  def test_a_page_too_small_for_the_records_is_refused
    icons = (1..300).to_h { |i| ["file-#{i}", [i, i]] }
    layout = DSStore::Layout.new(**LAYOUT.to_h, icons: icons)
    assert_raises(RuntimeError) { DSStore.render(layout) }
  end

  def test_the_buddy_hands_out_aligned_blocks_that_never_overlap
    buddy = DSStore::Buddy.new
    blocks = [32, 2048, 20, 4096, 100, 4096].map { |n| buddy.allocate(n) }
    blocks.each { |addr, width| assert_equal 0, addr % (1 << width) }
    spans = blocks.map { |addr, width| [addr, addr + (1 << width)] }.sort
    spans.each_cons(2) { |(_, e), (b, _)| assert_operator e, :<=, b }
  end

  private

  def folder_record(code)
    @reader.records.find { |name, c, _| name == "." && c == code }[2]
  end

  # The tagged fields after the fixed part of an alias record, by tag id.
  # Unicode tags carry a character count before the text.
  def alias_tags(bytes)
    pos = 150
    tags = {}
    loop do
      id, len = bytes[pos, 4].unpack("nn")
      break if id == 0xFFFF

      body = bytes[pos + 4, len]
      tags[id] = [14, 15].include?(id) ? body[2..] : body
      pos += 4 + len + (len.odd? ? 1 : 0)
    end
    tags
  end
end
