use super::{Event, Point, StrokeKey};

/// A bounded, uniformly sampled copy of the active path, independent of durable serialization.
/// `last` is kept separately so the replacement always ends at the most recent sample.
#[derive(Debug)]
pub(super) struct ActiveBrush {
    pub(super) key: StrokeKey,
    pub(super) id: String,
    width: f64,
    color: String,
    samples: Vec<Point>,
    stride: usize,
    count: usize,
    last: Point,
}

impl ActiveBrush {
    const CAPACITY: usize = 128;

    pub(super) fn new(key:StrokeKey,id:String,width:f64,color:String,first:Point)->Self {
        Self {key,id,width,color,samples:vec![first],stride:1,count:1,last:first}
    }

    pub(super) fn record(&mut self,point:Point)->bool {
        if point==self.last {return false;}
        if self.count.is_multiple_of(self.stride) {
            if self.samples.len()==Self::CAPACITY {
                self.samples=self.samples.iter().step_by(2).copied().collect();
                self.stride*=2;
            }
            self.samples.push(point);
        }
        self.count+=1;
        self.last=point;
        true
    }

    pub(super) fn checkpoint(&self,events:&mut Vec<Event>){
        let [x,y,p]=self.samples[0];
        events.push(Event::Begin{id:self.id.clone(),x,y,p,width:self.width,color:self.color.clone()});
        let mut points=self.samples[1..].to_vec();
        if !(self.count-1).is_multiple_of(self.stride){ points.push(self.last); }
        if !points.is_empty(){events.push(Event::Append{id:self.id.clone(),points});}
    }
}
