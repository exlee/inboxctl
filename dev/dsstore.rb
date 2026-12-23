# frozen_string_literal: true

# A .DS_Store for a disk image: the window Finder opens, its background
# picture, and where each icon sits.
#
# Finder writes this file itself when a person arranges a window, which is
# how disk images are usually dressed: mount, script Finder, unmount. A
# build runner started as a LaunchDaemon has no window server, so Finder is
# not available to it. This module writes the same bytes without Finder.
#
# The format is undocumented. The file is a buddy allocator holding one
# B-tree; the tree's records are (filename, four-letter code, typed value).
# Records against the filename "." describe the folder itself. The
# background picture is named by an alias record, Carbon's way of pointing
# at a file, embedded in a binary plist of icon-view settings.
#
# Required by dev/dmg_window.rb; kept out of it so the bytes can be tested
# without building an image. Ruby only, plus `plutil` for the plist.
module DSStore
  # What a disk image window looks like.
  #
  #   volume_name: the volume the .DS_Store ships on; the alias names it
  #   background:  picture path relative to the volume root, "/x/y.png"
  #   window:      [x, y, width, height] of the Finder window, in points
  #   icon_size:   icon edge in points
  #   text_size:   label size in points
  #   icons:       { "name on the volume" => [x, y] }, icon centres in points
  Layout = Struct.new(:volume_name, :background, :window, :icon_size, :text_size, :icons, keyword_init: true)

  def self.write(path, layout)
    File.binwrite(path, render(layout))
  end

  # The complete file, as bytes.
  def self.render(layout)
    records = folder_records(layout) +
      layout.icons.map { |name, (x, y)| Record.new(name, "Iloc", "blob", [x, y, 0xFFFFFFFF, 0xFFFF0000].pack("N4")) }
    records.sort!
    Store.new(records).to_s
  end

  # Records against ".": the window and the icon view.
  def self.folder_records(layout)
    x, y, w, h = layout.window
    window = {
      "ContainerShowSidebar" => false,
      "ShowSidebar" => false,
      "ShowStatusBar" => false,
      "ShowTabView" => false,
      "ShowToolbar" => false,
      "WindowBounds" => "{{#{x}, #{y}}, {#{w}, #{h}}}",
    }
    # The three colour keys stay even though the background is a picture:
    # without them Finder drops the whole record and opens a plain window
    # with icons at the default size.
    view = {
      "arrangeBy" => "none",
      "backgroundColorBlue" => 1.0,
      "backgroundColorGreen" => 1.0,
      "backgroundColorRed" => 1.0,
      "backgroundImageAlias" => Alias.new(volume_name: layout.volume_name, path: layout.background).to_s,
      "backgroundType" => 2,
      "gridOffsetX" => 0.0,
      "gridOffsetY" => 0.0,
      "gridSpacing" => 100.0,
      "iconSize" => layout.icon_size.to_f,
      "labelOnBottom" => true,
      "showIconPreview" => true,
      "showItemInfo" => false,
      "textSize" => layout.text_size.to_f,
      "viewOptionsVersion" => 1,
    }
    [
      Record.new(".", "bwsp", "blob", Plist.binary(window)),
      Record.new(".", "icvp", "blob", Plist.binary(view)),
      Record.new(".", "vSrn", "long", 1),
    ]
  end

  # One B-tree record. Finder keeps them ordered by filename, then code.
  Record = Struct.new(:filename, :code, :type, :value) do
    include Comparable

    def <=>(other)
      [filename.downcase, code] <=> [other.filename.downcase, other.code]
    end

    def to_s
      name = filename.encode("UTF-16BE").b
      [name.bytesize / 2].pack("N") + name + code + type + payload
    end

    def payload
      case type
      when "blob" then [value.bytesize].pack("N") + value.b
      when "long" then [value].pack("N")
      when "bool" then [value ? 1 : 0].pack("C")
      when "ustr"
        text = value.encode("UTF-16BE").b
        [text.bytesize / 2].pack("N") + text
      else raise ArgumentError, "unknown record type #{type}"
      end
    end
  end

  # The container: blocks in a buddy allocator, one leaf page holding
  # every record.
  class Store
    PAGE = 4096
    ROOT = 2048

    def initialize(records)
      @records = records
    end

    def to_s
      page = [0, @records.size].pack("NN") + @records.map(&:to_s).join
      raise "#{@records.size} records need #{page.bytesize} bytes, a page holds #{PAGE}" if page.bytesize > PAGE

      buddy = Buddy.new
      buddy.allocate(32) # the file header, addressed like any block
      blocks = [buddy.allocate(ROOT), buddy.allocate(20), buddy.allocate(PAGE)]
      root, superblock, leaf = blocks.map(&:first)

      file = ("\0" * (blocks.map { |a, w| a + (1 << w) }.max + 4)).b
      put = ->(addr, bytes) { file[addr + 4, bytes.bytesize] = bytes }
      file[0, 36] = [1, "Bud1", root, ROOT, root, "\0" * 16].pack("Na4NNNa16")
      put.call(root, bookkeeping(blocks, buddy))
      # Block 2 is the leaf; a tree of one page has no inner levels.
      put.call(superblock, [2, 0, @records.size, 1, PAGE].pack("N5"))
      put.call(leaf, page)
      file
    end

    # The root block: every block's address, the table of contents, and
    # the free lists.
    def bookkeeping(blocks, buddy)
      table = blocks.map { |addr, width| addr | width }
      table.fill(0, table.size...256)
      out = [blocks.size, 0].pack("NN") + table.pack("N*")
      out += [1].pack("N") + [4, "DSDB", 1].pack("Ca4N")
      buddy.free.each { |list| out += [list.size, *list].pack("N*") }
      out
    end
  end

  # Power-of-two blocks carved from a 2 GiB space, largest first.
  class Buddy
    attr_reader :free

    def initialize
      @free = Array.new(32) { [] }
      @free[31] << 0
    end

    # [address, width] of a block of at least `bytes`; sizes are 2**width.
    def allocate(bytes)
      width = [5, (bytes - 1).bit_length].max
      source = (width...32).find { |w| !@free[w].empty? } or raise "out of space"
      addr = @free[source].shift
      while source > width
        source -= 1
        @free[source] = (@free[source] + [addr + (1 << source)]).sort
      end
      [addr, width]
    end
  end

  # A Carbon alias record, version 2, pointing at `path` on the named
  # volume. Finder resolves it by volume name and POSIX path, so the
  # catalogue ids and dates need not be right, and here they are fixed.
  class Alias
    MAC_EPOCH = Time.utc(1904, 1, 1)
    STAMP = Time.utc(2026, 1, 1) - MAC_EPOCH

    TAG_FOLDER_NAME = 0
    TAG_CARBON_PATH = 2
    TAG_UNICODE_FILENAME = 14
    TAG_UNICODE_VOLUME_NAME = 15
    TAG_VOLUME_DATE = 16
    TAG_FILE_DATE = 17
    TAG_POSIX_PATH = 18
    TAG_MOUNT_POINT = 19
    TAG_END = 0xFFFF

    def initialize(volume_name:, path:)
      raise ArgumentError, "path is relative to the volume root: #{path}" unless path.start_with?("/")

      @volume = volume_name
      @path = path
    end

    def to_s
      filename = File.basename(@path)
      folder = File.basename(File.dirname(@path))
      carbon_path = ([@volume] + @path.split("/").reject(&:empty?)).join(":")

      out = ["\0\0\0\0", 0, 2].pack("a4nn").b
      out << [
        0, # a file, not a folder
        @volume.bytesize, @volume, STAMP.to_i,
        "H+", 0, # HFS+, fixed disk
        0, # folder id
        filename.bytesize, filename,
        0, STAMP.to_i, # file id, creation date
        "\0\0\0\0", "\0\0\0\0", # creator, type
        0xFFFF, 0xFFFF, # levels from and to the root: unknown
        0, "\0\0", "\0" * 10,
      ].pack("nCa27Na2nNCa63NNa4a4nnNa2a10")
      out << tag(TAG_FOLDER_NAME, folder)
      out << [TAG_VOLUME_DATE, 8, STAMP.to_i << 16, TAG_FILE_DATE, 8, STAMP.to_i << 16].pack("nnQ>nnQ>")
      out << tag(TAG_CARBON_PATH, carbon_path)
      out << unicode_tag(TAG_UNICODE_FILENAME, filename)
      out << unicode_tag(TAG_UNICODE_VOLUME_NAME, @volume)
      out << tag(TAG_POSIX_PATH, @path)
      out << tag(TAG_MOUNT_POINT, "/Volumes/#{@volume}")
      out << [TAG_END, 0].pack("nn")
      out[4, 2] = [out.bytesize].pack("n")
      out
    end

    private

    # Tags are word-aligned; an odd payload takes a byte of padding.
    def tag(id, bytes)
      bytes = bytes.b
      [id, bytes.bytesize].pack("nn") + bytes + (bytes.bytesize.odd? ? "\0" : "")
    end

    def unicode_tag(id, text)
      utf16 = text.encode("UTF-16BE").b
      [id, utf16.bytesize + 2, utf16.bytesize / 2].pack("nnn") + utf16
    end
  end

  # Binary property lists, through `plutil`: Ruby's standard library has no
  # writer for them, and every machine that builds an image has plutil.
  module Plist
    def self.binary(hash)
      xml = +%(<?xml version="1.0" encoding="UTF-8"?>\n<plist version="1.0"><dict>)
      hash.sort.each do |key, value|
        xml << "<key>#{key}</key>" << element(value)
      end
      xml << "</dict></plist>\n"
      command = RUBY_PLATFORM.include?("linux") ? %w[plistutil -f bin] : %w[plutil -convert binary1 -o - -]
      IO.popen(command, "r+b") do |plutil|
        plutil.write(xml)
        plutil.close_write
        plutil.read
      end
    end

    def self.element(value)
      case value
      when true then "<true/>"
      when false then "<false/>"
      when Integer then "<integer>#{value}</integer>"
      when Float then "<real>#{value}</real>"
      when String
        if value.encoding == Encoding::BINARY
          "<data>#{[value].pack("m0")}</data>"
        else
          "<string>#{value.gsub("&", "&amp;").gsub("<", "&lt;")}</string>"
        end
      else raise ArgumentError, "no plist form for #{value.class}"
      end
    end
  end
end
