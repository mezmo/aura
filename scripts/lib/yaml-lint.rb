# Strict YAML checks for scripts/lint-deploy.sh.
#
#   ruby yaml-lint.rb dup FILE...      duplicate mapping keys
#   ruby yaml-lint.rb compose FILE...  duplicate keys, and every published
#                                      port bound to 127.0.0.1
#
# FILE `-` reads standard input and names it YAML_LINT_LABEL in messages.
# Helm, yq and compose all keep the last of two equal keys without a word,
# so this walks the parse tree rather than the loaded values. Keys compare
# by their text: Helm turns values into JSON, where `1` and "1" are one key.
# The port check resolves aliases and merge keys as compose does; one it
# cannot resolve is a finding, never a pass.
# Exit 1 lists every finding; a file that does not parse is a finding too.
require 'psych'

LOOPBACK = '127.0.0.1'.freeze

def scalar_text(node)
  node.is_a?(Psych::Nodes::Scalar) ? node.value : nil
end

def each_pair(mapping)
  mapping.children.each_slice(2) { |key, value| yield key, value }
end

def duplicate_keys(node, path, label, findings)
  case node
  when Psych::Nodes::Mapping
    seen = {}
    each_pair(node) do |key, value|
      text = scalar_text(key)
      if text && text != '<<'
        if seen.key?(text)
          findings << "#{label}:#{key.start_line + 1}: duplicate key " \
                      "#{path}#{text} (first at line #{seen[text] + 1})"
        else
          seen[text] = key.start_line
        end
      end
      duplicate_keys(value, "#{path}#{text || '?'}.", label, findings)
    end
  when Psych::Nodes::Sequence
    node.children.each_with_index do |child, i|
      duplicate_keys(child, "#{path}#{i}.", label, findings)
    end
  when Psych::Nodes::Stream, Psych::Nodes::Document
    node.children.each { |child| duplicate_keys(child, path, label, findings) }
  end
end

# A form the port check cannot resolve: a finding, never a pass.
class Unresolved < StandardError
  attr_reader :node

  def initialize(node, message)
    @node = node
    super(message)
  end
end

# Values as compose loads them: an alias is the node its anchor names, and
# a merge key (`<<: *a` or `<<: [*a, *b]`) adds the keys of each mapping it
# names. A mapping's own keys win over merged ones, and an earlier merge
# source over a later one.
class Resolver
  def initialize(doc)
    @targets = {}.compare_by_identity
    index_aliases(doc, {})
  end

  def deref(node)
    return node unless node.is_a?(Psych::Nodes::Alias)

    @targets[node] || raise(Unresolved.new(node, "unknown alias *#{node.anchor}"))
  end

  def value(mapping, name)
    mapping = deref(mapping)
    return nil unless mapping.is_a?(Psych::Nodes::Mapping)

    _key, found = pairs(mapping)[name]
    found && deref(found)
  end

  # key text => [key node, value node]
  def pairs(mapping, stack = [])
    if stack.any? { |seen| seen.equal?(mapping) }
      raise Unresolved.new(mapping, 'merge key refers to itself')
    end

    own = {}
    merged = {}
    each_pair(mapping) do |key, value|
      text = scalar_text(deref(key))
      if text == '<<'
        merge_sources(value).each do |source|
          pairs(source, stack + [mapping]).each do |k, v|
            merged[k] = v unless merged.key?(k)
          end
        end
      elsif text
        own[text] = [key, value]
      end
    end
    merged.merge(own)
  end

  private

  # In document order: an alias names the latest node defined with its
  # anchor before it.
  def index_aliases(node, anchors)
    if node.is_a?(Psych::Nodes::Alias)
      @targets[node] = anchors[node.anchor] if anchors.key?(node.anchor)
      return
    end
    anchors[node.anchor] = node if node.respond_to?(:anchor) && node.anchor
    (node.children || []).each { |child| index_aliases(child, anchors) }
  end

  def merge_sources(value)
    source = deref(value)
    list = if source.is_a?(Psych::Nodes::Sequence)
             source.children.map { |child| deref(child) }
           else
             [source]
           end
    unless list.all? { |m| m.is_a?(Psych::Nodes::Mapping) }
      raise Unresolved.new(source, 'merge key is not a mapping or a ' \
                                   'list of mappings')
    end

    list
  end
end

# A short-syntax entry binds loopback only when it starts with the address;
# a long-syntax entry when its host_ip is the address.
def loopback_port?(resolver, entry)
  case entry
  when Psych::Nodes::Scalar
    entry.value.start_with?("#{LOOPBACK}:")
  when Psych::Nodes::Mapping
    scalar_text(resolver.value(entry, 'host_ip')) == LOOPBACK
  else
    false
  end
end

def describe_port(resolver, entry)
  text = scalar_text(entry)
  return text.inspect if text
  return 'an entry that is not a port' unless entry.is_a?(Psych::Nodes::Mapping)

  host_ip = scalar_text(resolver.value(entry, 'host_ip'))
  "long syntax with host_ip #{host_ip ? host_ip.inspect : 'unset'}"
end

def service_ports(resolver, name, service, label, findings)
  ports = resolver.value(service, 'ports')
  return unless ports

  unless ports.is_a?(Psych::Nodes::Sequence)
    findings << "#{label}:#{ports.start_line + 1}: services." \
                "#{name}.ports is not a list"
    return
  end
  ports.children.each do |child|
    entry = resolver.deref(child)
    next if loopback_port?(resolver, entry)

    findings << "#{label}:#{entry.start_line + 1}: services." \
                "#{name} publishes #{describe_port(resolver, entry)} " \
                "on every interface; bind it to #{LOOPBACK}"
  end
end

# A compose document is a mapping; services, when present, a mapping of
# mappings. Any other shape is a finding: the port check would read it as
# a file with no ports.
def open_ports(doc, label, findings)
  resolver = Resolver.new(doc)
  root = resolver.deref(doc.root)
  unless root.is_a?(Psych::Nodes::Mapping)
    findings << "#{label}:#{doc.root.start_line + 1}: the document is not a mapping"
    return
  end
  services = resolver.value(root, 'services')
  return if services.nil?

  unless services.is_a?(Psych::Nodes::Mapping)
    findings << "#{label}:#{services.start_line + 1}: services is not a mapping"
    return
  end
  resolver.pairs(services).each do |name, (_key, value)|
    service = resolver.deref(value)
    if service.is_a?(Psych::Nodes::Mapping)
      service_ports(resolver, name, service, label, findings)
    else
      findings << "#{label}:#{service.start_line + 1}: services.#{name} " \
                  'is not a mapping'
    end
  end
rescue Unresolved => e
  findings << "#{label}:#{e.node.start_line + 1}: #{e.message}; " \
              'the port check cannot resolve it'
end

mode = ARGV.shift
unless %w[dup compose].include?(mode) && !ARGV.empty?
  warn 'usage: yaml-lint.rb dup|compose FILE...'
  exit 2
end

findings = []
ARGV.each do |file|
  label = file == '-' ? ENV.fetch('YAML_LINT_LABEL', 'stdin') : file
  begin
    text = file == '-' ? $stdin.read : File.read(file)
    stream = Psych.parse_stream(text, filename: label)
  rescue Psych::SyntaxError, SystemCallError => e
    findings << "#{label}: #{e.message}"
    next
  end
  duplicate_keys(stream, '', label, findings)
  next unless mode == 'compose'

  if stream.children.empty?
    findings << "#{label}: no YAML document"
    next
  end
  stream.children.each { |doc| open_ports(doc, label, findings) }
end

findings.each { |finding| warn finding }
exit(findings.empty? ? 0 : 1)
