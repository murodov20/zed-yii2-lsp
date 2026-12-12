<?php

namespace app\widgets;

use app\models\Post;
use yii\base\Widget;

class Card extends Widget
{
    /** @var string Size of the card. */
    public $size = 'small';

    public function run()
    {
        return $this->render('@app/views/shared/card', ['post' => new Post()]);
    }
}
